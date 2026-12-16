//! `prro admin archive-import` — the ONE entrance into the archive.
//!
//! In order, nothing written until every check passed:
//! 1. the file's own sha256 (a raw read). A file already imported to the end changes nothing
//!    (`ALREADY IMPORTED`);
//! 2. pass 1 — the whole file streamed ([`super::file::FilePass`]): gzip, format, trailer,
//!    each record against its own document ([`super::verify`]); then the chain walk, a fiscal
//!    number on two documents, and each record against the archive as it is (the same
//!    document already there is skipped; a different document under an archived fiscal
//!    number, or the same document archived with another status or number, is refused);
//! 3. the anchor, from the MAIN database (read only): the file's tip must be the seed an
//!    adoption of the register on this gateway took (`chain_seed_transitions`, source
//!    `ADOPTED` — any of them, a register may be adopted again), or a document this gateway
//!    issued — and then EVERY record of the file must be one of its ledger, with the identical
//!    content hash: an issued record one it issued, a voided record one it voided (else
//!    REFUSED, `ANCHOR_MISMATCH`: a file ending in our document cannot carry a foreign one
//!    past the adoption anchor); when this gateway holds an adoption
//!    record and the tip is neither, REFUSED (`ANCHOR_MISMATCH`); with no adoption record here
//!    it is reported "not anchored";
//! 4. a dry run stops here: it reported everything and wrote nothing;
//! 5. pass 2 — the file streamed again, each record checked again and compared, every field,
//!    with the record pass 1 checked (`FILE_CHANGED` otherwise, before its batch is written:
//!    a file changed between the passes never gets an unchecked record into the archive),
//!    and at the end the whole file's hash once more. Written in short batch transactions on
//!    the ARCHIVE database only (`with_immediate`; the batch is read, decoded and hashed
//!    BEFORE its transaction opens — frozen invariant #1). The run row (keyed by the file's
//!    sha256) and the gaps are written first; `completed_at` last. A run cut off half-way
//!    resumes: the documents it already wrote are skipped;
//! 6. one audit row in the MAIN database for a real run — imported, already imported or
//!    refused — counts and hashes only. Never for a dry run.
//!
//! The exchange file is left where it is; its name and sha256 are recorded. Which lock the
//! caller holds is the command's business (`super::cli`): the archive's own, never one the
//! service or an operator action needs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use prro_archive_contract::{hex_lower, Header, Status};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use super::file::{FileFacts, FilePass};
use super::store::{self, ReadOpen, RunRow};
use super::verify::{walk, ChainReport, Link, Verified};
use super::Refusal;
use crate::db::models::enums::Severity;
use crate::db::repositories::{audit_log, chain_seed_transitions};
use crate::db::tx::with_immediate;

/// A real run that archived documents (INFO).
pub const IMPORTED_EVENT: &str = "ARCHIVE_IMPORTED";
/// A real run of a file imported before: nothing changed (INFO).
pub const ALREADY_EVENT: &str = "ARCHIVE_IMPORT_ALREADY_DONE";
/// A real run that was refused: nothing was archived (WARNING).
pub const REFUSED_EVENT: &str = "ARCHIVE_IMPORT_REFUSED";

/// Documents per write transaction.
pub const DEFAULT_BATCH_SIZE: usize = 500;

/// Called after each committed batch with the number of batches so far (tests only).
#[cfg(feature = "test-support")]
pub type AfterBatch = std::sync::Arc<dyn Fn(usize) + Send + Sync>;

/// Called between pass 1 and pass 2 (tests only).
#[cfg(feature = "test-support")]
pub type BeforePassTwo = std::sync::Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct ImportOptions {
    /// Report everything a real run would do; write nothing.
    pub dry_run: bool,
    pub batch_size: usize,
    /// Stop after this many document batches, as a power cut would — to test the resume.
    #[cfg(feature = "test-support")]
    pub stop_after_batches: Option<usize>,
    /// Run after each committed batch, outside any transaction — to hold an import half-way
    /// in a test.
    #[cfg(feature = "test-support")]
    pub after_batch: Option<AfterBatch>,
    /// Run between pass 1 and pass 2 — to change the file under an import in a test.
    #[cfg(feature = "test-support")]
    pub before_pass_two: Option<BeforePassTwo>,
}

impl ImportOptions {
    pub fn new(dry_run: bool) -> Self {
        ImportOptions {
            dry_run,
            batch_size: DEFAULT_BATCH_SIZE,
            #[cfg(feature = "test-support")]
            stop_after_batches: None,
            #[cfg(feature = "test-support")]
            after_batch: None,
            #[cfg(feature = "test-support")]
            before_pass_two: None,
        }
    }

    fn batch_done(&self, _batches: usize) {
        #[cfg(feature = "test-support")]
        if let Some(hook) = &self.after_batch {
            hook(_batches);
        }
    }

    fn before_pass_two(&self) {
        #[cfg(feature = "test-support")]
        if let Some(hook) = &self.before_pass_two {
            hook();
        }
    }

    fn stop_after(&self) -> Option<usize> {
        #[cfg(feature = "test-support")]
        {
            self.stop_after_batches
        }
        #[cfg(not(feature = "test-support"))]
        {
            None
        }
    }
}

/// What the file's tip is anchored to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Anchor {
    /// The seed an adoption of the register on this gateway took (its time, UTC).
    Adoption { adopted_at: String },
    /// A document this gateway issued.
    Ledger,
    /// Neither, and this gateway holds no adoption record of the register.
    NotAnchored,
    /// The file carries no issued document: nothing to anchor.
    NoTip,
}

impl Anchor {
    /// The archive's `anchor` column.
    pub fn column(&self) -> &'static str {
        match self {
            Anchor::Adoption { .. } => "ADOPTION",
            Anchor::Ledger => "LEDGER",
            Anchor::NotAnchored | Anchor::NoTip => "NONE",
        }
    }
}

/// What pass 1 found — everything a dry run reports.
#[derive(Debug, Clone)]
pub struct Plan {
    pub file_name: String,
    pub file: FileFacts,
    pub header: Header,
    pub by_kind: BTreeMap<&'static str, u64>,
    pub issued: u64,
    pub voided: u64,
    pub issued_offline: u64,
    pub unchecked_claims: u64,
    pub chain: ChainReport,
    pub anchor: Anchor,
    /// Records the archive holds already (skipped).
    pub already: u64,
    /// Records a real run adds.
    pub to_add: u64,
    /// An earlier run of this file that did not finish (it resumes).
    pub resumes: Option<RunRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    WouldImport,
    Imported {
        run_id: i64,
        added: u64,
        resumed: bool,
    },
    AlreadyImported {
        run_id: i64,
        completed_at: String,
    },
    /// Stopped on purpose half-way (`stop_after_batches`, tests only).
    Interrupted {
        run_id: i64,
        added: u64,
    },
    Refused(Refusal),
}

#[derive(Debug, Clone)]
pub struct Report {
    pub archive_path: PathBuf,
    pub file_sha256: Option<[u8; 32]>,
    pub plan: Option<Plan>,
    pub outcome: Outcome,
    /// The audit row could not be written (the import itself stands).
    pub audit_error: Option<String>,
}

/// One record's key, kept from pass 1.
struct Key {
    hash: [u8; 32],
    fiscal_id: Option<String>,
    status: Status,
    line: u64,
}

fn file_sha256(path: &Path) -> Result<[u8; 32], Refusal> {
    let unreadable =
        |e: std::io::Error| Refusal::new("FILE_UNREADABLE", format!("{}: {e}", path.display()));
    let mut file = std::fs::File::open(path).map_err(unreadable)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(unreadable)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

/// A record as pass 1 checked it — every field the archive stores comes from it — so pass 2
/// writes only what was checked. Fails closed: a record that cannot be digested is refused
/// (`RECORD_INVALID` at its line), never given a default digest that would compare equal.
// Unreachable: Record's derived Serialize has strings, ints, bools, unit enums, a string-keyed Value.
fn record_digest(line: u64, record: &prro_archive_contract::Record) -> Result<[u8; 32], Refusal> {
    let bytes = serde_json::to_vec(record).map_err(|e| {
        Refusal::at(
            "RECORD_INVALID",
            line,
            format!("the record cannot be digested: {e}"),
        )
    })?;
    Ok(Sha256::digest(bytes).into())
}

fn main_db(e: sqlx::Error) -> Refusal {
    Refusal::new("MAIN_DATABASE", format!("reading the main database: {e}"))
}

fn archive_db(e: impl std::fmt::Display) -> Refusal {
    Refusal::new("ARCHIVE_UNREADABLE", format!("the archive database: {e}"))
}

/// The anchor of the file's `tip` (module docs, step 3). `issued` — every record of the file
/// that is not voided, `voided` — every voided one (each its content hash and line). `main`
/// is `None` when there is no main database to read (a dry run on a gateway that never
/// started).
///
/// The "ledger" anchor takes no header field on trust: it holds only when EVERY record of the
/// file is a document of this register in this gateway's ledger, with the identical content
/// hash — an issued record one this gateway issued, a voided record one the own-history export
/// maps to VOIDED (`own_history::ledger_status`: signed and never issued, or issued offline and
/// refused by the tax service). A file whose newest document is one of ours but that carries
/// anything else is refused, so it can never carry a foreign document past the adoption anchor.
pub async fn anchor(
    main: Option<&SqlitePool>,
    register_fn: &str,
    tip: Option<[u8; 32]>,
    issued: &[([u8; 32], u64)],
    voided: &[([u8; 32], u64)],
) -> Result<Anchor, Refusal> {
    let Some(tip) = tip else {
        return Ok(Anchor::NoTip);
    };
    let Some(main) = main else {
        return Ok(Anchor::NotAnchored);
    };
    let adopted: Vec<(Vec<u8>, String)> = sqlx::query_as(
        "SELECT new_seed, created_at FROM chain_seed_transitions \
         WHERE fiscal_number = ? AND source = ? ORDER BY lnd_at_write, rowid",
    )
    .bind(register_fn)
    .bind(chain_seed_transitions::SOURCE_ADOPTED)
    .fetch_all(main)
    .await
    .map_err(main_db)?;
    if let Some((_, at)) = adopted.iter().find(|(seed, _)| seed[..] == tip[..]) {
        return Ok(Anchor::Adoption {
            adopted_at: at.clone(),
        });
    }
    // The register's documents in this gateway's ledger, by content hash: (state, offline
    // ordinal, server number, hash) — the issued ones, and the ones the export maps to VOIDED.
    type LedgerRow = (String, Option<i64>, Option<String>, Vec<u8>);
    let ledger: Vec<LedgerRow> = sqlx::query_as(
        "SELECT state, offline_fiscal_no, server_fiscal_no, unsigned_xml_sha256 \
         FROM fiscal_documents WHERE fiscal_number = ? AND unsigned_xml_sha256 IS NOT NULL",
    )
    .bind(register_fn)
    .fetch_all(main)
    .await
    .map_err(main_db)?;
    let mut ours: HashSet<Vec<u8>> = HashSet::new();
    let mut ours_voided: HashSet<Vec<u8>> = HashSet::new();
    for (state, offline, server, hash) in ledger {
        if crate::db::repositories::fiscal_documents::is_issued(&state, offline, server.as_deref())
        {
            ours.insert(hash.clone());
        }
        if super::own_history::ledger_status(&state, offline, server.as_deref())
            == Ok(Status::Voided)
        {
            ours_voided.insert(hash);
        }
    }
    if ours.contains(&tip[..]) {
        if let Some((hash, line)) = issued.iter().find(|(hash, _)| !ours.contains(&hash[..])) {
            return Err(Refusal::at(
                "ANCHOR_MISMATCH",
                *line,
                format!(
                    "the file's newest document is one this gateway issued, but this one ({}) \
                     is not a document of its ledger: a file that ends in this gateway's own \
                     document must carry only its own documents",
                    hex_lower(hash)
                ),
            ));
        }
        if let Some((hash, line)) = voided
            .iter()
            .find(|(hash, _)| !ours_voided.contains(&hash[..]))
        {
            return Err(Refusal::at(
                "ANCHOR_MISMATCH",
                *line,
                format!(
                    "the file's newest document is one this gateway issued, but this is a \
                     voided record that is not in this gateway's ledger ({}): a file that ends \
                     in this gateway's own document must carry only its own documents",
                    hex_lower(hash)
                ),
            ));
        }
        return Ok(Anchor::Ledger);
    }
    if adopted.is_empty() {
        return Ok(Anchor::NotAnchored);
    }
    Err(Refusal::new(
        "ANCHOR_MISMATCH",
        format!(
            "the file's newest document is {}, but this gateway adopted register {register_fn} \
             at {} — the file does not end where the adoption began (export again, to the \
             register's last document)",
            hex_lower(&tip),
            adopted
                .iter()
                .map(|(seed, at)| format!("{} ({at})", hex_lower(seed)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    ))
}

/// Run the import (module docs). `main` — the main database: read for the anchor, one audit
/// row for a real run. The caller holds whatever lock the command needs.
pub async fn import(
    main: Option<&SqlitePool>,
    archive_path: &Path,
    file: &Path,
    opts: &ImportOptions,
) -> Report {
    let mut report = Report {
        archive_path: archive_path.to_path_buf(),
        file_sha256: None,
        plan: None,
        outcome: Outcome::WouldImport,
        audit_error: None,
    };
    let result = run(main, archive_path, file, opts, &mut report).await;
    report.outcome = match result {
        Ok(outcome) => outcome,
        Err(refusal) => Outcome::Refused(refusal),
    };
    if !opts.dry_run {
        if let Some(main) = main {
            if let Err(e) = audit(main, &report).await {
                report.audit_error = Some(e.to_string());
            }
        }
    }
    report
}

async fn run(
    main: Option<&SqlitePool>,
    archive_path: &Path,
    file: &Path,
    opts: &ImportOptions,
    report: &mut Report,
) -> Result<Outcome, Refusal> {
    let file_name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    // 1. The file's own hash, and the archive as it is (never created by a check).
    let sha256 = file_sha256(file)?;
    report.file_sha256 = Some(sha256);
    let reader = match store::open_for_reading(archive_path).await? {
        ReadOpen::Absent => None,
        ReadOpen::Open { pool, .. } => Some(pool),
    };
    let previous = match &reader {
        Some(pool) => store::run_by_file(pool, &sha256)
            .await
            .map_err(archive_db)?,
        None => None,
    };
    if let Some(RunRow {
        run_id,
        completed_at: Some(completed_at),
        ..
    }) = &previous
    {
        if let Some(pool) = reader {
            pool.close().await;
        }
        return Ok(Outcome::AlreadyImported {
            run_id: *run_id,
            completed_at: completed_at.clone(),
        });
    }

    // 2. Pass 1: the whole file, every record checked.
    let mut pass = FilePass::open(file)?;
    let header = pass.header().clone();
    let mut links: Vec<Link> = Vec::new();
    let mut keys: Vec<Key> = Vec::new();
    let mut digests: Vec<[u8; 32]> = Vec::new();
    let mut by_kind: BTreeMap<&'static str, u64> = BTreeMap::new();
    let (mut issued, mut voided, mut issued_offline, mut unchecked_claims) = (0, 0, 0, 0);
    while let Some(v) = pass.next_record()? {
        *by_kind.entry(v.facts.kind.as_str()).or_default() += 1;
        if v.voided() {
            voided += 1;
        } else {
            issued += 1;
        }
        if v.facts.offline_code.is_some() {
            issued_offline += 1;
        }
        unchecked_claims += u64::from(v.unchecked_claims);
        digests.push(record_digest(v.line, &v.record)?);
        links.push(Link {
            line: v.line,
            hash: v.content_sha256,
            previous: v.facts.previous_hash,
            voided: v.voided(),
        });
        keys.push(Key {
            hash: v.content_sha256,
            fiscal_id: v.record.fiscal_id.clone(),
            status: v.record.status,
            line: v.line,
        });
    }
    let facts = pass.finish()?;
    if facts.sha256 != sha256 {
        return Err(Refusal::new(
            "FILE_CHANGED",
            "the file changed while it was being read",
        ));
    }
    let chain = walk(&links)?;
    let mut ids: HashMap<&str, u64> = HashMap::new();
    for key in &keys {
        if let Some(id) = key.fiscal_id.as_deref() {
            if let Some(first) = ids.insert(id, key.line) {
                return Err(Refusal::at(
                    "DUPLICATE_FISCAL_ID_IN_FILE",
                    key.line,
                    format!(
                        "fiscal number {} names two different documents (lines {first} and {})",
                        super::bounded(id),
                        key.line
                    ),
                ));
            }
        }
    }

    // Each record against the archive as it is.
    let resumes = previous.filter(|run| run.completed_at.is_none());
    let mut already: HashSet<[u8; 32]> = HashSet::new();
    let mut already_before = 0u64;
    if let Some(pool) = &reader {
        for key in &keys {
            let held = store::held(
                pool,
                &header.register_fn,
                &key.hash,
                key.fiscal_id.as_deref(),
            )
            .await
            .map_err(archive_db)?;
            if let Some((status, fiscal_id, run_id)) = held.same_content {
                if status != key.status.as_str() || fiscal_id != key.fiscal_id {
                    return Err(Refusal::at(
                        "RECORD_CONFLICT",
                        key.line,
                        format!(
                            "this document is archived already as {status} with fiscal number \
                             {}, the file says {} with {}",
                            fiscal_id.as_deref().map_or("none".into(), super::bounded),
                            key.status.as_str(),
                            key.fiscal_id
                                .as_deref()
                                .map_or("none".into(), super::bounded)
                        ),
                    ));
                }
                already.insert(key.hash);
                if resumes.as_ref().map(|r| r.run_id) != Some(run_id) {
                    already_before += 1;
                }
                continue;
            }
            if let Some(other) = held.same_fiscal_id {
                return Err(Refusal::at(
                    "FISCAL_ID_CONFLICT",
                    key.line,
                    format!(
                        "fiscal number {} is archived already for another document (sha256 {}), \
                         this one is {}",
                        key.fiscal_id
                            .as_deref()
                            .map(super::bounded)
                            .unwrap_or_default(),
                        hex_lower(&other),
                        hex_lower(&key.hash)
                    ),
                ));
            }
        }
    }
    if let Some(pool) = reader {
        pool.close().await;
    }

    // 3. The anchor.
    let (voided_links, issued_links): (Vec<&Link>, Vec<&Link>) =
        links.iter().partition(|l| l.voided);
    let issued_records: Vec<([u8; 32], u64)> =
        issued_links.iter().map(|l| (l.hash, l.line)).collect();
    let voided_records: Vec<([u8; 32], u64)> =
        voided_links.iter().map(|l| (l.hash, l.line)).collect();
    let anchor = anchor(
        main,
        &header.register_fn,
        chain.tip,
        &issued_records,
        &voided_records,
    )
    .await?;
    let to_add = keys.len() as u64 - already.len() as u64;
    report.plan = Some(Plan {
        file_name: file_name.clone(),
        file: facts.clone(),
        header: header.clone(),
        by_kind,
        issued,
        voided,
        issued_offline,
        unchecked_claims,
        chain: chain.clone(),
        anchor: anchor.clone(),
        already: already.len() as u64,
        to_add,
        resumes: resumes.clone(),
    });

    // 4. A dry run stops here.
    if opts.dry_run {
        return Ok(Outcome::WouldImport);
    }

    // 5. Pass 2.
    opts.before_pass_two();
    let pool = store::open_for_import(archive_path)
        .await
        .map_err(archive_db)?;
    let outcome = write(
        &pool,
        file,
        &file_name,
        &facts,
        &header,
        &chain,
        &anchor,
        &digests,
        &already,
        already_before,
        resumes.as_ref(),
        opts,
    )
    .await;
    pool.close().await;
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn write(
    pool: &SqlitePool,
    file: &Path,
    file_name: &str,
    facts: &FileFacts,
    header: &Header,
    chain: &ChainReport,
    anchor: &Anchor,
    digests: &[[u8; 32]],
    already: &HashSet<[u8; 32]>,
    already_before: u64,
    resumes: Option<&RunRow>,
    opts: &ImportOptions,
) -> Result<Outcome, Refusal> {
    let lines_sha256 = prro_archive_contract::parse_hex32(&facts.summary.lines_sha256)
        .ok_or_else(|| Refusal::new("TRAILER_MISMATCH", "the trailer's hash"))?;
    let run_id = match resumes {
        Some(run) => run.run_id,
        None => {
            let new_run = store::NewRun {
                file_sha256: facts.sha256,
                file_name: file_name.to_string(),
                file_bytes: facts.bytes,
                header: header.clone(),
                record_count: facts.summary.record_count,
                lines_sha256,
                chain_tip: chain.tip,
                starts_after: chain.starts_after,
                gaps: chain.gaps.clone(),
                anchor: anchor.column(),
                already: already_before,
            };
            with_immediate(pool, move |tx| {
                Box::pin(async move { Ok(store::insert_run_tx(tx, &new_run).await?) })
            })
            .await
            .map_err(archive_db)?
        }
    };

    let changed = |line: u64| {
        Refusal::at(
            "FILE_CHANGED",
            line,
            "the file is not the one that was checked: run the import again",
        )
    };
    let mut pass = FilePass::open(file)?;
    let mut index = 0usize;
    let mut added = 0u64;
    let mut batches = 0usize;
    let batch_size = opts.batch_size.max(1);
    loop {
        // Read, decode and hash the next batch OUTSIDE any transaction.
        let mut batch: Vec<Verified> = Vec::with_capacity(batch_size);
        let mut end = false;
        while batch.len() < batch_size {
            let Some(v) = pass.next_record()? else {
                end = true;
                break;
            };
            // The record exactly as pass 1 checked it (its content, its fiscal number, its
            // status, every other field the archive stores) — else nothing of it is written.
            if digests.get(index) != Some(&record_digest(v.line, &v.record)?) {
                return Err(changed(v.line));
            }
            index += 1;
            if !already.contains(&v.content_sha256) {
                batch.push(v);
            }
        }
        if !batch.is_empty() {
            let source = header.source_program.clone();
            added += with_immediate(pool, move |tx| {
                Box::pin(async move {
                    Ok(store::insert_documents_tx(tx, run_id, &source, &batch).await?)
                })
            })
            .await
            .map_err(archive_db)?;
            batches += 1;
            if opts.stop_after() == Some(batches) {
                return Ok(Outcome::Interrupted { run_id, added });
            }
            opts.batch_done(batches);
        }
        if end {
            break;
        }
    }
    // The whole file is the one pass 1 checked (its header and trailer included); the same
    // hash means the same records, so no count needs comparing.
    let again = pass.finish()?;
    if again.sha256 != facts.sha256 {
        return Err(Refusal::new(
            "FILE_CHANGED",
            "the file is not the one that was checked: run the import again",
        ));
    }
    with_immediate(pool, move |tx| {
        Box::pin(async move { Ok(store::complete_run_tx(tx, run_id, already_before).await?) })
    })
    .await
    .map_err(archive_db)?;
    Ok(Outcome::Imported {
        run_id,
        added,
        resumed: resumes.is_some(),
    })
}

/// The audit row of a real run: counts and hashes only.
async fn audit(main: &SqlitePool, report: &Report) -> sqlx::Result<i64> {
    let register = report
        .plan
        .as_ref()
        .map_or_else(|| "-".to_string(), |p| p.header.register_fn.clone());
    let hex = |h: Option<[u8; 32]>| h.map(|h| hex_lower(&h));
    let mut payload = serde_json::json!({
        "file_sha256": hex(report.file_sha256),
    });
    if let Some(plan) = &report.plan {
        payload["schema_version"] = plan.header.schema_version.clone().into();
        payload["records"] = plan.file.summary.record_count.into();
        payload["issued"] = plan.issued.into();
        payload["voided"] = plan.voided.into();
        payload["gaps"] = (plan.chain.gaps.len() as u64).into();
        payload["chain_tip_sha256"] = hex(plan.chain.tip).into();
        payload["starts_after_sha256"] = hex(plan.chain.starts_after).into();
        payload["anchor"] = plan.anchor.column().into();
        payload["already_archived"] = plan.already.into();
    }
    let (event, severity) = match &report.outcome {
        Outcome::Imported {
            run_id,
            added,
            resumed,
        } => {
            payload["run_id"] = (*run_id).into();
            payload["added"] = (*added).into();
            payload["resumed"] = (*resumed).into();
            (IMPORTED_EVENT, Severity::Info)
        }
        Outcome::Interrupted { run_id, added } => {
            payload["run_id"] = (*run_id).into();
            payload["added"] = (*added).into();
            payload["interrupted"] = true.into();
            (IMPORTED_EVENT, Severity::Warning)
        }
        Outcome::AlreadyImported { run_id, .. } => {
            payload["run_id"] = (*run_id).into();
            (ALREADY_EVENT, Severity::Info)
        }
        Outcome::Refused(refusal) => {
            payload["code"] = refusal.code.into();
            payload["line"] = refusal.line.into();
            (REFUSED_EVENT, Severity::Warning)
        }
        Outcome::WouldImport => return Ok(0),
    };
    audit_log::append(
        main,
        "archive",
        &register,
        event,
        severity,
        None,
        Some(&payload.to_string()),
    )
    .await
}
