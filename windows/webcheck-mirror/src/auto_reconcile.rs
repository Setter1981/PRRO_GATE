//! The mirror compares, by itself, each shift it has closed on the gateway — with the code of
//! the `reconcile` command ([`reconcile::check_shift`]) — while `run --follow` or the service
//! runs.
//!
//! * **Which shifts.** After every pass the journal's new complete lines are read. A recorded
//!   `ReportZ` (whichever way 1C reached WebCheck) that WebCheck accepted and whose
//!   `Z_REPORT` step the gateway issued names a shift closed on both sides. Its register is the
//!   one of the `--fn-map` pairs whose recorded shift that `ReportZ` closed.
//! * **When.** At once, unless WebCheck's Z may still be coming: 1C asks its status read (which
//!   carries the Z) right after the `ReportZ`, and the tee may not have written it yet. Then the
//!   shift waits [`SETTLE`] from when it was found, and is compared with whatever the recording
//!   holds by then (the sum of its receipts, if still no Z).
//! * **Once.** Every compared shift is a line of `reconcile.jsonl` beside the journal
//!   ([`results_path`]); a shift with a line there is never compared again, after a restart
//!   either — the file of verdicts IS the memory of what was compared, so the two cannot
//!   disagree. A shift whose line could not be written is compared again later. Deleting the
//!   file has every shift of the journal compared afresh.
//! * **Never in the way.** It runs between two passes, reads the recording only when a shift
//!   is due, asks the gateway with a short timeout ([`READ_TIMEOUT`]). Whatever fails — the
//!   gateway does not answer the Z query, a file cannot be read or written — is counted
//!   (`reconcile_failed`), said, and tried again after [`RETRY_AFTER`]; the mirroring goes on
//!   untouched. Nothing here sends a command or writes the state file or the journal.
//! * **Reported.** `reconcile.jsonl` (stays on the PC) holds the pair, the shift's open and Z
//!   times, the verdict and the differing lines with both sides' values. The heartbeat (which
//!   leaves the PC) gets counts by verdict and, for a shift that differs, an error `z_differs`
//!   naming the differing lines by name only: no sum, no register or tax number, no cashier,
//!   no goods.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

use crate::heartbeat::{counter, kind, rfc3339_utc, Detail, Heartbeat, TEXT_MAX_CHARS};
use crate::reconcile::{
    self, check_shift, journal_z_reports, webcheck_shifts, Cell, GatewayReader, GatewayZRef,
    HttpReader, Mark, Pair, ShiftCheck, WebcheckShift,
};
use crate::run::{spool_files, Settings};
use crate::translate::webcheck_call;

/// The file of verdicts, beside the journal.
pub const RESULTS_FILE: &str = "reconcile.jsonl";
/// How long a shift whose Z the recording does not hold yet waits for 1C's status read.
pub const SETTLE: Duration = Duration::from_secs(60);
/// How long after a failure the same thing is tried again.
pub const RETRY_AFTER: Duration = Duration::from_secs(300);
/// How long the gateway may take to answer the Z query.
pub const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// `reconcile.jsonl` of a journal: the same folder.
pub fn results_path(journal: &Path) -> PathBuf {
    journal.with_file_name(RESULTS_FILE)
}

/// A recorded `ReportZ`: `ts`, `pid`, `n` — its key in the journal and in `reconcile.jsonl`.
type Key = (String, u32, u64);

/// A shift closed on both sides, not compared yet.
struct Waiting {
    /// When it was found in the journal.
    seen: Instant,
    /// Not looked at before.
    due: Instant,
}

/// What could not be done. The text says what failed, never a value: it goes to the heartbeat.
#[derive(Debug, Clone, Copy)]
enum Failure {
    GatewayUnanswered,
    SpoolUnreadable,
    JournalUnreadable,
    ResultsUnreadable,
    ResultsUnwritable,
}

impl Failure {
    fn what(self) -> &'static str {
        match self {
            Self::GatewayUnanswered => "the gateway did not answer the query for its Z",
            Self::SpoolUnreadable => "the recording could not be read",
            Self::JournalUnreadable => "the journal could not be read",
            Self::ResultsUnreadable => "reconcile.jsonl could not be read",
            Self::ResultsUnwritable => "reconcile.jsonl could not be written",
        }
    }
}

/// The verdict of a compared shift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Equal,
    Differs,
    NotCompared,
}

impl Verdict {
    /// As the report's «Підсумок» says it.
    fn text(self) -> &'static str {
        match self {
            Self::Equal => "EQUAL",
            Self::Differs => "DIFFERS",
            Self::NotCompared => "NOT COMPARED",
        }
    }

    fn counter(self) -> &'static str {
        match self {
            Self::Equal => counter::SHIFTS_EQUAL,
            Self::Differs => counter::SHIFTS_DIFFER,
            Self::NotCompared => counter::SHIFTS_NOT_COMPARED,
        }
    }
}

/// Why a shift of the journal is not in the recording.
const NOT_IN_RECORDING: &str = "цього ReportZ немає серед змін кас --fn-map у записі";

/// The mirror's own reconciliation of closed shifts; [`AutoReconcile::step`] after every pass.
pub struct AutoReconcile {
    folder: PathBuf,
    journal: PathBuf,
    results: PathBuf,
    pairs: Vec<Pair>,
    reader: Box<dyn GatewayReader>,
    heartbeat: Option<Heartbeat>,
    settle: Duration,
    retry_after: Duration,
    /// `reconcile.jsonl` has been read: `done` is what it holds.
    started: bool,
    /// `reconcile.jsonl` ends with a line end (or is empty): a torn last line is not glued to
    /// the next one.
    results_whole: bool,
    /// Bytes of the journal read, up to the end of its last complete line.
    journal_read: u64,
    /// The gateway's Z of each recorded `ReportZ`, as the journal says (the latest line wins).
    numbers: BTreeMap<Key, GatewayZRef>,
    /// Compared: in `reconcile.jsonl`.
    done: BTreeSet<Key>,
    waiting: BTreeMap<Key, Waiting>,
    /// After a failure that is not one shift's: nothing before.
    paused_until: Option<Instant>,
}

impl AutoReconcile {
    /// Shifts of the spool `folder` closed by the `ReportZ` lines of `journal`, for `pairs`
    /// (WebCheck's register → the gateway's), the gateway's Z read with `reader`. With a
    /// heartbeat, its four counters are there at 0 from now on.
    pub fn new(
        folder: &Path,
        journal: &Path,
        pairs: Vec<Pair>,
        reader: Box<dyn GatewayReader>,
        heartbeat: Option<&Heartbeat>,
    ) -> Self {
        if let Some(heartbeat) = heartbeat {
            for name in [
                counter::SHIFTS_EQUAL,
                counter::SHIFTS_DIFFER,
                counter::SHIFTS_NOT_COMPARED,
                counter::RECONCILE_FAILED,
            ] {
                heartbeat.add(name, 0);
            }
        }
        Self {
            folder: folder.to_path_buf(),
            journal: journal.to_path_buf(),
            results: results_path(journal),
            pairs,
            reader,
            heartbeat: heartbeat.cloned(),
            settle: SETTLE,
            retry_after: RETRY_AFTER,
            started: false,
            results_whole: true,
            journal_read: 0,
            numbers: BTreeMap::new(),
            done: BTreeSet::new(),
            waiting: BTreeMap::new(),
            paused_until: None,
        }
    }

    /// As `run` and the service are set up: every `--fn-map` pair, the gateway read over its
    /// reprint route at `--gateway` (a register's own address from `--gateway-map`).
    pub fn for_settings(settings: &Settings, heartbeat: Option<&Heartbeat>) -> Self {
        let reader = settings.gateway_by_register.iter().fold(
            HttpReader::new(&settings.gateway, READ_TIMEOUT),
            |reader, (fiscal_number, base)| reader.with_register(fiscal_number, base),
        );
        let pairs = settings
            .config
            .fn_map
            .iter()
            .map(|(webcheck, gateway)| Pair {
                webcheck: webcheck.clone(),
                gateway: gateway.clone(),
            })
            .collect();
        Self::new(
            &settings.folder,
            &settings.journal,
            pairs,
            Box::new(reader),
            heartbeat,
        )
    }

    /// Other waits than [`SETTLE`] and [`RETRY_AFTER`] (tests).
    pub fn with_timing(mut self, settle: Duration, retry_after: Duration) -> Self {
        self.settle = settle;
        self.retry_after = retry_after;
        self
    }

    /// `reconcile.jsonl`.
    pub fn results(&self) -> &Path {
        &self.results
    }

    /// Compare what is due now; returns the lines to log.
    pub fn step(&mut self) -> Vec<String> {
        self.step_at(Instant::now())
    }

    /// As [`Self::step`], at `now`.
    pub fn step_at(&mut self, now: Instant) -> Vec<String> {
        let mut log = Vec::new();
        if self.paused_until.is_some_and(|until| now < until) {
            return log;
        }
        self.paused_until = None;
        if !self.started {
            match read_results(&self.results) {
                Ok((done, whole)) => {
                    self.done = done;
                    self.results_whole = whole;
                    self.started = true;
                }
                Err(e) => {
                    let detail = format!("{}: {e}", self.results.display());
                    self.pause(now, &mut log, Failure::ResultsUnreadable, &detail);
                    return log;
                }
            }
        }
        if let Err(e) = self.read_journal(now) {
            let detail = format!("{}: {e}", self.journal.display());
            self.pause(now, &mut log, Failure::JournalUnreadable, &detail);
            return log;
        }
        self.compare_due(now, &mut log);
        log
    }

    /// The journal's new complete lines: the shifts they close join the waiting ones.
    fn read_journal(&mut self, now: Instant) -> std::io::Result<()> {
        let length = match std::fs::metadata(&self.journal) {
            Ok(metadata) => metadata.len(),
            // No journal yet: nothing was sent.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        if length < self.journal_read {
            // Replaced or cut by hand: read from its start again.
            self.journal_read = 0;
            self.numbers.clear();
        }
        if length == self.journal_read {
            return Ok(());
        }
        let mut file = std::fs::File::open(&self.journal)?;
        file.seek(SeekFrom::Start(self.journal_read))?;
        let mut bytes = Vec::new();
        file.take(length - self.journal_read)
            .read_to_end(&mut bytes)?;
        // Only complete lines: the last one may be in the middle of being written.
        let Some(end) = bytes.iter().rposition(|b| *b == b'\n') else {
            return Ok(());
        };
        let text = String::from_utf8_lossy(&bytes[..=end]);
        self.journal_read += u64::try_from(end + 1).unwrap_or(u64::MAX);
        self.numbers.extend(journal_z_reports(&text));
        for raw in text.lines() {
            let Some(key) = closed_on_both_sides(raw) else {
                continue;
            };
            if !self.done.contains(&key) {
                self.waiting.entry(key).or_insert(Waiting {
                    seen: now,
                    due: now,
                });
            }
        }
        Ok(())
    }

    fn compare_due(&mut self, now: Instant, log: &mut Vec<String>) {
        let due: Vec<Key> = self
            .waiting
            .iter()
            .filter(|(_, waiting)| waiting.due <= now)
            .map(|(key, _)| key.clone())
            .collect();
        if due.is_empty() {
            return;
        }
        let shifts = match self.closed_shifts(&due) {
            Ok(shifts) => shifts,
            Err(detail) => {
                for key in &due {
                    self.failed(now, log, key, Failure::SpoolUnreadable, &detail);
                }
                return;
            }
        };
        for key in due {
            let Some((pair, shift)) = shifts.get(&key) else {
                self.record(now, log, &key, None);
                continue;
            };
            let Some(z) = shift.closed.as_ref() else {
                continue;
            };
            if z.z.awaits_status_read() {
                let settled = self.waiting.get(&key).map_or(now, |w| w.seen + self.settle);
                if now < settled {
                    if let Some(waiting) = self.waiting.get_mut(&key) {
                        waiting.due = settled;
                    }
                    continue;
                }
            }
            let check = check_shift(shift, z, &self.numbers, pair, &mut *self.reader);
            match &check.outcome {
                Err(not) if not.unanswered => {
                    self.failed(now, log, &key, Failure::GatewayUnanswered, &not.reason);
                }
                _ => self.record(now, log, &key, Some((pair, shift, &check))),
            }
        }
    }

    /// WebCheck's recorded shifts that the `due` keys closed, with their pair.
    fn closed_shifts(&self, due: &[Key]) -> Result<BTreeMap<Key, (Pair, WebcheckShift)>, String> {
        let files = spool_files(&self.folder).map_err(|e| e.to_string())?;
        let mut found = BTreeMap::new();
        for pair in &self.pairs {
            for shift in webcheck_shifts(&files, &pair.webcheck)? {
                let Some(key) = shift.closed.as_ref().map(|z| (z.ts.clone(), z.pid, z.n)) else {
                    continue;
                };
                if due.contains(&key) {
                    found.insert(key, (pair.clone(), shift));
                }
            }
        }
        Ok(found)
    }

    /// A shift is compared (or cannot be, for a reason in the data): its line in
    /// `reconcile.jsonl`, its count, and what is said about it.
    fn record(
        &mut self,
        now: Instant,
        log: &mut Vec<String>,
        key: &Key,
        found: Option<(&Pair, &WebcheckShift, &ShiftCheck)>,
    ) {
        let (line, told) = result_line(key, found);
        if let Err(e) = self.append(&line) {
            let detail = format!("{}: {e}", self.results.display());
            self.failed(now, log, key, Failure::ResultsUnwritable, &detail);
            return;
        }
        self.done.insert(key.clone());
        self.waiting.remove(key);
        if let Some(heartbeat) = &self.heartbeat {
            heartbeat.add(told.verdict.counter(), 1);
            if let Some((kind, text)) = heartbeat_entry(&told, heartbeat.detail()) {
                heartbeat.error(kind, &text);
            }
        }
        let mut said = json!({
            "webcheck": line["webcheck"],
            "gateway": line["gateway"],
            "z_at": key.0,
            "verdict": told.verdict.text(),
        });
        match told.verdict {
            Verdict::Differs => {
                said["differing"] = told.differing.iter().map(|d| d.label.clone()).collect();
            }
            Verdict::NotCompared => said["reason"] = line["reason"].clone(),
            Verdict::Equal => {}
        }
        log.push(json!({ "reconcile": said }).to_string());
    }

    /// A line to `reconcile.jsonl`, whole, in one write.
    fn append(&mut self, line: &Value) -> std::io::Result<()> {
        let mut text = String::new();
        if !self.results_whole {
            text.push('\n');
        }
        text.push_str(&line.to_string());
        text.push('\n');
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.results)
            .and_then(|mut file| file.write_all(text.as_bytes()));
        // A write that failed may have left part of the line.
        self.results_whole = written.is_ok();
        written
    }

    /// One shift could not be compared now: counted, said, tried again later.
    fn failed(
        &mut self,
        now: Instant,
        log: &mut Vec<String>,
        key: &Key,
        failure: Failure,
        detail: &str,
    ) {
        if let Some(waiting) = self.waiting.get_mut(key) {
            waiting.due = now + self.retry_after;
        }
        let when = reconcile::when(&key.0);
        let again = self.retry_after.as_secs();
        if let Some(heartbeat) = &self.heartbeat {
            heartbeat.add(counter::RECONCILE_FAILED, 1);
            heartbeat.error(
                kind::RECONCILE_FAILED,
                &format!(
                    "the shift closed {when} was not compared: {}; tried again in {again} s",
                    failure.what()
                ),
            );
        }
        log.push(format!(
            "reconcile: the shift closed by call {}:{}:{} was not compared: {}: {detail}; trying again in {again} s",
            key.0,
            key.1,
            key.2,
            failure.what()
        ));
    }

    /// Nothing can be compared now: counted, said, nothing tried before `retry_after`.
    fn pause(&mut self, now: Instant, log: &mut Vec<String>, failure: Failure, detail: &str) {
        self.paused_until = Some(now + self.retry_after);
        let again = self.retry_after.as_secs();
        if let Some(heartbeat) = &self.heartbeat {
            heartbeat.add(counter::RECONCILE_FAILED, 1);
            heartbeat.error(
                kind::RECONCILE_FAILED,
                &format!(
                    "no shift is compared: {}; tried again in {again} s",
                    failure.what()
                ),
            );
        }
        log.push(format!(
            "reconcile: no shift is compared: {}: {detail}; trying again in {again} s",
            failure.what()
        ));
    }
}

/// The key of a journal line that is a `ReportZ` closed on both sides: WebCheck accepted it
/// and the gateway issued its `Z_REPORT` step. The verbs as `run` journals them.
fn closed_on_both_sides(raw: &str) -> Option<Key> {
    let record: Value = serde_json::from_str(raw).ok()?;
    if webcheck_call(record["verb"].as_str()?) != "ReportZ" {
        return None;
    }
    if record["webcheck_accepted"] != json!(true) {
        return None;
    }
    let issued = record["steps"].as_array()?.iter().any(|step| {
        step["command_type"] == "Z_REPORT"
            && step["ok"] == json!(true)
            && step["fiscal_id"]
                .as_str()
                .is_some_and(|id| !id.trim().is_empty())
    });
    if !issued {
        return None;
    }
    Some((
        record["ts"].as_str()?.to_owned(),
        u32::try_from(record["pid"].as_u64()?).ok()?,
        record["n"].as_u64()?,
    ))
}

/// The keys `reconcile.jsonl` holds, and whether it ends with a line end. No file: none. A
/// line that cannot be read (torn by a power cut) holds none.
fn read_results(path: &Path) -> std::io::Result<(BTreeSet<Key>, bool)> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((BTreeSet::new(), true)),
        Err(e) => return Err(e),
    };
    let done = text
        .lines()
        .filter_map(|raw| {
            let line: Value = serde_json::from_str(raw).ok()?;
            let call = &line["z_call"];
            Some((
                call["ts"].as_str()?.to_owned(),
                u32::try_from(call["pid"].as_u64()?).ok()?,
                call["n"].as_u64()?,
            ))
        })
        .collect();
    Ok((done, text.is_empty() || text.ends_with('\n')))
}

/// A differing line of a compared shift, as printed: its name, WebCheck's value, the gateway's,
/// the difference (gateway − WebCheck).
struct Differing {
    label: String,
    webcheck: String,
    gateway: String,
    difference: String,
}

/// What the heartbeat may be told about a compared shift (how much — [`heartbeat_entry`]).
struct Told {
    verdict: Verdict,
    /// The recorded `ReportZ`'s time.
    z_ts: String,
    /// The recorded `OpenShift`'s; `None` before the recording or when the shift is not found.
    opened_at: Option<String>,
    /// Where WebCheck's figures came from; `None` when the shift is not in the recording.
    side: Option<Side>,
    differing: Vec<Differing>,
    reason: Option<String>,
}

#[derive(Debug, Clone, Copy)]
enum Side {
    /// Its own Z, from the recording.
    Z,
    /// Rebuilt from the recorded receipts; why there is no Z, as a code.
    Receipts(&'static str),
}

/// A compared shift's line of `reconcile.jsonl` (amounts included: the file stays on the PC),
/// and what the heartbeat may be told of it.
fn result_line(key: &Key, found: Option<(&Pair, &WebcheckShift, &ShiftCheck)>) -> (Value, Told) {
    let mut line = json!({
        "compared_at": rfc3339_utc(SystemTime::now()),
        "z_call": {"ts": key.0, "pid": key.1, "n": key.2},
        "webcheck": null,
        "gateway": null,
        "opened_at": null,
        "z_at": key.0,
    });
    let mut told = Told {
        verdict: Verdict::NotCompared,
        z_ts: key.0.clone(),
        opened_at: None,
        side: None,
        differing: Vec::new(),
        reason: None,
    };
    let Some((pair, shift, check)) = found else {
        line["verdict"] = json!(Verdict::NotCompared.text());
        line["reason"] = json!(NOT_IN_RECORDING);
        told.reason = Some(NOT_IN_RECORDING.to_owned());
        return (line, told);
    };
    line["webcheck"] = json!(pair.webcheck);
    line["gateway"] = json!(pair.gateway);
    line["opened_at"] = json!(shift.opened_at);
    told.opened_at.clone_from(&shift.opened_at);
    line["webcheck_side"] = json!(match check.summed_because {
        None => "z_report",
        Some(_) => "receipts",
    });
    told.side = Some(match check.summed_because {
        None => Side::Z,
        Some(why) => Side::Receipts(reconcile::not_recorded_code(why)),
    });
    if let Some(why) = check.summed_because {
        line["receipts_because"] = json!(why);
    }
    if check.left_out > 0 {
        line["left_out"] = json!(check.left_out);
    }
    if let Some(processes) = check.server_processes {
        line["entrance"] = json!("server");
        line["processes"] = json!(processes);
    }
    match &check.outcome {
        Err(not) => {
            line["reason"] = json!(not.reason);
            told.reason = Some(not.reason.clone());
        }
        Ok(comparison) => {
            let lines: Vec<_> = comparison
                .lines
                .iter()
                .filter(|l| l.mark == Mark::Differs)
                .collect();
            line["differing"] = lines
                .iter()
                .map(|l| {
                    json!({
                        "line": l.label,
                        "webcheck": cell_value(&l.webcheck),
                        "gateway": cell_value(&l.gateway),
                        "difference": reconcile::difference(l),
                    })
                })
                .collect();
            line["allowed"] = json!(comparison.allowed);
            told.differing = lines
                .iter()
                .map(|l| Differing {
                    label: l.label.clone(),
                    webcheck: reconcile::cell_text(&l.webcheck),
                    gateway: reconcile::cell_text(&l.gateway),
                    difference: reconcile::difference(l),
                })
                .collect();
            told.verdict = if told.differing.is_empty() {
                Verdict::Equal
            } else {
                Verdict::Differs
            };
        }
    }
    line["verdict"] = json!(told.verdict.text());
    (line, told)
}

/// A cell as `reconcile.jsonl` holds it: a sum as the report prints it, a count as a number.
fn cell_value(cell: &Cell) -> Value {
    match cell {
        Cell::Sum(_) => json!(reconcile::cell_text(cell)),
        Cell::Count(count) => json!(count),
        Cell::Code(code) => json!(code),
        Cell::Absent => Value::Null,
    }
}

/// The heartbeat's entry about a compared shift, if `detail` gives it one.
///
/// * `full`: a shift that differs — its open and Z times, where WebCheck's figures came from,
///   and each differing line: `<name> <WebCheck> → <gateway> (<difference>)`; one not compared
///   — the same head and the reason.
/// * `names`: the Z time and the differing lines by name only; the reason of one not compared.
/// * `off`: nothing.
///
/// Never a person, a tax or register number, goods: a line's name is a fixed phrase, a tax-group
/// letter and a payment form's name, and a long number in a form's name (free text) is left
/// out; the values are a Z's totals. The text fits [`TEXT_MAX_CHARS`]: lines that do not are
/// counted ("+N more lines"), never dropped silently.
fn heartbeat_entry(told: &Told, detail: Detail) -> Option<(&'static str, String)> {
    if detail == Detail::Off {
        return None;
    }
    let when = reconcile::when(&told.z_ts);
    let head = match (detail, told.side) {
        (Detail::Full, Some(side)) => {
            let opened = told
                .opened_at
                .as_deref()
                .map_or_else(|| "before the recording".to_owned(), reconcile::when);
            let side = match side {
                Side::Z => "WebCheck by its Z".to_owned(),
                Side::Receipts(code) => format!("WebCheck summed from receipts, {code}"),
            };
            format!("Z {when} (opened {opened}, {side})")
        }
        _ => format!("Z {when}"),
    };
    match told.verdict {
        Verdict::Equal => None,
        Verdict::NotCompared => Some((
            kind::Z_NOT_COMPARED,
            format!(
                "{head} was not compared: {}",
                without_long_numbers(told.reason.as_deref().unwrap_or(""))
            ),
        )),
        Verdict::Differs => {
            let n = told.differing.len();
            let lines = if n == 1 { "line" } else { "lines" };
            let (head, pieces): (String, Vec<String>) = if detail == Detail::Full {
                (
                    format!("{head} differs in {n} {lines}, WebCheck → gateway (difference): "),
                    told.differing
                        .iter()
                        .map(|d| {
                            format!(
                                "{} {} → {} ({})",
                                without_long_numbers(&d.label),
                                d.webcheck,
                                d.gateway,
                                d.difference
                            )
                        })
                        .collect(),
                )
            } else {
                (
                    format!("{head} differs in {n} {lines}: "),
                    told.differing
                        .iter()
                        .map(|d| without_long_numbers(&d.label))
                        .collect(),
                )
            };
            Some((kind::Z_DIFFERS, fitted(head, &pieces)))
        }
    }
}

/// `head` and as many of `pieces` (joined by `; `) as fit [`TEXT_MAX_CHARS`], then how many
/// did not ("+N more lines").
fn fitted(head: String, pieces: &[String]) -> String {
    let count = |text: &str| text.chars().count();
    let more = |n: usize, first: bool| {
        format!(
            "{}+{n} more {}",
            if first { "" } else { "; " },
            if n == 1 { "line" } else { "lines" }
        )
    };
    let mut text = head;
    for (at, piece) in pieces.iter().enumerate() {
        let separator = if at == 0 { "" } else { "; " };
        let left_after = pieces.len() - at - 1;
        let room_after = if left_after == 0 {
            0
        } else {
            count(&more(left_after, false))
        };
        if count(&text) + count(separator) + count(piece) + room_after <= TEXT_MAX_CHARS {
            text.push_str(separator);
            text.push_str(piece);
        } else {
            text.push_str(&more(pieces.len() - at, at == 0));
            break;
        }
    }
    text
}

/// `text` with every run of four or more digits replaced by `…`.
fn without_long_numbers(text: &str) -> String {
    let mut out = String::new();
    let mut digits = String::new();
    for c in text.chars().chain(std::iter::once('\0')) {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        if digits.chars().count() >= 4 {
            out.push('…');
        } else {
            out.push_str(&digits);
        }
        digits.clear();
        if c != '\0' {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_numbers_are_left_out_of_a_name_short_ones_stay() {
        assert_eq!(
            without_long_numbers("Оплата «КАРТКА 41111111», продаж"),
            "Оплата «КАРТКА …», продаж"
        );
        assert_eq!(without_long_numbers("Група №13"), "Група №13");
        assert_eq!(
            without_long_numbers("Оплата «ФОРМА 5», продаж"),
            "Оплата «ФОРМА 5», продаж"
        );
        assert_eq!(without_long_numbers("1234"), "…");
    }

    #[test]
    fn lines_that_do_not_fit_are_counted_never_dropped_silently() {
        let pieces: Vec<String> = (0..30)
            .map(|i| format!("Оборот продажу, група №{i} 1234567.89 → 0.00 (-1234567.89)"))
            .collect();
        let text = fitted(
            "Z 2026-12-07 21:05:13 differs in 30 lines: ".to_owned(),
            &pieces,
        );
        assert!(text.chars().count() <= TEXT_MAX_CHARS, "{text}");
        let shown = pieces.iter().filter(|p| text.contains(p.as_str())).count();
        assert!(shown >= 5, "{text}");
        assert!(
            text.ends_with(&format!("; +{} more lines", 30 - shown)),
            "{text}"
        );
        // Everything fits: nothing more is said.
        assert_eq!(
            fitted("h: ".to_owned(), &["a".to_owned(), "b".to_owned()]),
            "h: a; b"
        );
        // Not even one line fits.
        let long = "x".repeat(TEXT_MAX_CHARS);
        assert_eq!(fitted("h: ".to_owned(), &[long]), "h: +1 more line");
    }

    #[test]
    fn the_results_file_is_beside_the_journal() {
        assert_eq!(
            results_path(Path::new("rig/mirror/journal.jsonl")),
            Path::new("rig/mirror/reconcile.jsonl")
        );
    }
}
