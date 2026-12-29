//! What a Windows print queue says of its printer and of one of our jobs, as version 2 answers it: the
//! flags of a printer as a [`Status`] ([`status_of`]), a job watched look by look ([`Watch`]), and what
//! became of a job the service deleted, kept for whoever asks for it again ([`Fate`]).
//!
//! The Windows calls are behind the seam of [`crate::spooler`]; nothing here calls anything.
//!
//! **What this cannot tell.** The flags are what a driver or a port monitor told Windows, and many tell
//! nothing. So a queue without a flag is never said to be ready, and a job that left the queue was given
//! to the printer, which is not the same as printed on paper.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use print_contract::v2::{self, reason, QueueSeen, Ready, Status, StatusReason, StatusSource};
use print_contract::Outcome;

use crate::spooler::flags::*;
use crate::spooler::{
    job_words, printer_problems, Follow, JobLook, JobView, PrinterView, PRINTER_NOT_READY,
};

/// How long a queue must show that a job cannot be printed, look after look, before the job is
/// answered `failed`: drivers set such a flag for a moment and take it back.
pub const TROUBLE_LASTS: Duration = Duration::from_secs(1);

/// And how many looks in a row at the least, when the looks themselves are slow.
pub const TROUBLE_LOOKS: u32 = 3;

/// What the print system says of a printer and its queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueView {
    pub printer: PrinterView,
    /// The jobs in it, any program's; `None`: it was not said.
    pub jobs: Option<u32>,
}

/// The flags of a printer that let paper come out, in words: with [`PRINTER_NOT_READY`] all there are.
const PRINTER_ELSE: [(u32, &str); 10] = [
    (PRINTER_STATUS_IO_ACTIVE, "sending or receiving"),
    (PRINTER_STATUS_BUSY, "busy"),
    (PRINTER_STATUS_PRINTING, "printing"),
    (PRINTER_STATUS_WAITING, "waiting"),
    (PRINTER_STATUS_PROCESSING, "processing"),
    (PRINTER_STATUS_INITIALIZING, "initializing"),
    (PRINTER_STATUS_WARMING_UP, "warming up"),
    (PRINTER_STATUS_TONER_LOW, "toner low"),
    (PRINTER_STATUS_POWER_SAVE, "saving power"),
    (PRINTER_STATUS_DRIVER_UPDATE_NEEDED, "driver update needed"),
];

/// The reason a flag of [`PRINTER_NOT_READY`] is told by.
fn reason_of(flag: u32) -> StatusReason {
    match flag {
        PRINTER_STATUS_PAUSED => StatusReason::QueuePaused,
        PRINTER_STATUS_OFFLINE | PRINTER_STATUS_NOT_AVAILABLE | PRINTER_STATUS_SERVER_OFFLINE => {
            StatusReason::QueueOffline
        }
        PRINTER_STATUS_PAPER_OUT => StatusReason::QueuePaperOut,
        PRINTER_STATUS_PAPER_JAM => StatusReason::QueuePaperJam,
        PRINTER_STATUS_DOOR_OPEN => StatusReason::QueueDoorOpen,
        PRINTER_STATUS_USER_INTERVENTION
        | PRINTER_STATUS_MANUAL_FEED
        | PRINTER_STATUS_OUTPUT_BIN_FULL => StatusReason::QueueUserIntervention,
        _ => StatusReason::QueueError,
    }
}

/// Whether the printer can print now, by its queue: `no` or `unknown`, never `yes`.
pub fn status_of(view: &QueueView) -> Status {
    let PrinterView { status, attributes } = view.printer;
    let offline = attributes & PRINTER_ATTRIBUTE_WORK_OFFLINE != 0;
    let shown = PRINTER_NOT_READY
        .iter()
        .filter(|(flag, _)| status & flag != 0)
        .map(|(flag, _)| reason_of(*flag))
        .chain(offline.then_some(StatusReason::QueueOffline));
    let mut reasons: Vec<StatusReason> = Vec::new();
    for reason in shown {
        if !reasons.contains(&reason) {
            reasons.push(reason);
        }
    }
    Status {
        ready: if reasons.is_empty() {
            Ready::Unknown
        } else {
            Ready::No
        },
        reasons,
        source: StatusSource::WindowsQueue,
    }
}

/// Every flag that is set, in words, and the jobs in the queue.
pub fn shown_by(view: &QueueView) -> v2::WindowsQueue {
    let PrinterView { status, attributes } = view.printer;
    let others = PRINTER_ELSE.iter().filter(|(flag, _)| status & flag != 0);
    let mut flags = printer_problems(status, attributes);
    flags.extend(others.map(|(_, word)| *word));
    v2::WindowsQueue {
        flags: flags.into_iter().map(String::from).collect(),
        jobs: view.jobs,
    }
}

/// What a look that found no trouble says.
pub const NOTHING_TOLD: &str =
    "the Windows queue reports no trouble, which does not mean that the printer is ready: many \
     drivers report nothing";

/// Why a job cannot be printed now, by what the queue shows of it: a code of [`v2::reason`], and the
/// queue's words.
fn job_trouble(job: &JobView) -> Option<(&'static str, String)> {
    let codes = [
        (JOB_STATUS_PAPEROUT, reason::QUEUE_PAPER_OUT),
        (
            JOB_STATUS_USER_INTERVENTION,
            reason::QUEUE_USER_INTERVENTION,
        ),
        (JOB_STATUS_OFFLINE, reason::QUEUE_OFFLINE),
        (
            JOB_STATUS_ERROR | JOB_STATUS_BLOCKED_DEVQ,
            reason::QUEUE_ERROR,
        ),
    ];
    let (_, code) = codes
        .into_iter()
        .find(|(flags, _)| job.status & flags != 0)?;
    let words = job_words(job.status).join(", ");
    Some(match job.status_text.trim() {
        "" => (code, words),
        text => (code, format!("{words} ({text:?})")),
    })
}

/// What became of a job in a Windows queue, and what its caller is told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watched {
    pub queue: QueueSeen,
    /// One of [`v2::reason`], for a `failed`.
    pub code: Option<&'static str>,
    pub text: Option<String>,
}

impl Watched {
    fn of(queue: QueueSeen, text: Option<String>) -> Watched {
        Watched {
            queue,
            code: None,
            text,
        }
    }

    /// It is not known to have left the queue.
    pub fn waiting(text: Option<String>) -> Watched {
        Watched::of(QueueSeen::Waiting, text)
    }

    /// It is not in the queue any more, or is marked printed there.
    pub fn delivered() -> Watched {
        Watched::of(QueueSeen::Delivered, None)
    }

    pub fn outcome(&self) -> Outcome {
        match self.queue {
            QueueSeen::Delivered => Outcome::Printed,
            QueueSeen::Stuck | QueueSeen::Cancelled => Outcome::Failed,
            QueueSeen::Waiting | QueueSeen::Deleted | QueueSeen::Unknown => {
                Outcome::AcceptedNotFinished
            }
        }
    }

    /// The job is still in the queue: one that `queue_stuck_job` = `cancel` deletes.
    pub fn is_left_there(&self) -> bool {
        matches!(self.queue, QueueSeen::Stuck | QueueSeen::Waiting)
    }

    /// This job, once the service had it deleted.
    pub fn cancelled(self) -> Watched {
        let was = self.text.unwrap_or_else(|| {
            "the wait ran out, and the job was still in the Windows queue".to_string()
        });
        Watched {
            queue: QueueSeen::Cancelled,
            code: Some(self.code.unwrap_or(reason::QUEUE_JOB_CANCELLED)),
            text: Some(format!(
                "{was}; the service deleted it from the queue (queue_stuck_job is \"cancel\"): what \
                 the printer had taken of it may be on paper"
            )),
        }
    }

    /// The same with one more thing said.
    pub fn and(self, more: &str) -> Watched {
        let text = match self.text {
            Some(text) => format!("{text}; {more}"),
            None => more.to_string(),
        };
        Watched {
            text: Some(text),
            ..self
        }
    }
}

/// A job handed to a Windows queue, watched look by look. What ends it, and what is said when the wait
/// runs out, is version 1's ([`Follow`]); here a trouble that lasts ends it too.
#[derive(Debug, Default)]
pub struct Watch {
    follow: Follow,
    /// The first look of those in a row that showed a trouble, and how many there were.
    trouble: Option<(Instant, u32)>,
}

impl Watch {
    pub fn new() -> Watch {
        Watch::default()
    }

    /// One look, made at `at`; `Some` once it is known what became of the job.
    pub fn see(&mut self, look: JobLook, at: Instant) -> Option<Watched> {
        let shown = match &look {
            JobLook::There(job) => job_trouble(job),
            JobLook::Gone | JobLook::NotRead(_) => None,
        };
        match self.follow.see(look) {
            Some((Outcome::Printed, _)) => return Some(Watched::delivered()),
            Some((_, text)) => return Some(Watched::of(QueueSeen::Deleted, text)),
            None => {}
        }
        // One that is being deleted there has no other trouble.
        let Some((code, words)) = shown.filter(|_| !self.is_being_deleted()) else {
            self.trouble = None;
            return None;
        };
        let (since, looks) = self.trouble.map_or((at, 1), |(since, n)| (since, n + 1));
        self.trouble = Some((since, looks));
        let lasted = at.saturating_duration_since(since);
        (lasted >= TROUBLE_LASTS && looks >= TROUBLE_LOOKS).then(|| Watched {
            queue: QueueSeen::Stuck,
            code: Some(code),
            text: Some(format!(
                "the Windows queue has shown for {:.1} s that the job cannot be printed: {words}. \
                 The queue holds the job: it may print when the printer is put right",
                lasted.as_secs_f64()
            )),
        })
    }

    /// Somebody deletes it in the queue.
    pub fn is_being_deleted(&self) -> bool {
        self.follow.is_being_deleted()
    }

    /// The wait ran out.
    pub fn end(self) -> Watched {
        let queue = if self.is_being_deleted() {
            QueueSeen::Deleted
        } else {
            QueueSeen::Waiting
        };
        Watched::of(queue, self.follow.end().1)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum End {
    /// The service is having it deleted.
    Deleting,
    Deleted(Watched),
}

/// Whether the service itself deleted a job, shared by all who ask about it: such a one must not be told
/// as printed because it is not in the queue any more.
#[derive(Debug, Clone, Default)]
pub struct Fate(Arc<Mutex<Option<End>>>);

impl PartialEq for Fate {
    fn eq(&self, other: &Fate) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.get() == other.get()
    }
}

impl Eq for Fate {}

impl Fate {
    fn get(&self) -> Option<End> {
        self.0.lock().expect("a job's fate").clone()
    }

    /// What is told of the job; `None`: the service has not deleted it.
    pub fn cancelled(&self) -> Option<Watched> {
        match self.get()? {
            End::Deleted(watched) => Some(watched),
            End::Deleting => None,
        }
    }

    /// The service has deleted the job, or is about to: what a look finds is its own doing.
    pub fn is_taken(&self) -> bool {
        self.get().is_some()
    }

    /// Before Windows is asked to delete the job. `false`: another request has done that.
    pub fn take(&self) -> bool {
        let mut end = self.0.lock().expect("a job's fate");
        let free = end.is_none();
        if free {
            *end = Some(End::Deleting);
        }
        free
    }

    /// How that ended: the job was deleted, or it is what it was.
    pub fn settle(&self, watched: &Watched) {
        let deleted = watched.queue == QueueSeen::Cancelled;
        *self.0.lock().expect("a job's fate") = deleted.then(|| End::Deleted(watched.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many flags a printer's status has.
    const FLAGS: usize = 27;

    fn view(status: u32, attributes: u32) -> QueueView {
        QueueView {
            printer: PrinterView { status, attributes },
            jobs: None,
        }
    }

    fn there(status: u32) -> JobLook {
        JobLook::There(JobView {
            status,
            status_text: String::new(),
            document: "sale-1".into(),
        })
    }

    /// The looks in turn, one every `every`, until one of them ends it; how many there were.
    fn watched(every: Duration, looks: &[JobLook]) -> (usize, Watched) {
        let start = Instant::now();
        let mut watch = Watch::new();
        for (n, look) in looks.iter().enumerate() {
            if let Some(end) = watch.see(look.clone(), start + every * n as u32) {
                return (n + 1, end);
            }
        }
        (looks.len(), watch.end())
    }

    #[test]
    fn every_flag_of_a_printer_has_its_word_and_the_bad_ones_a_reason() {
        for bit in 0..FLAGS {
            let flag = 1u32 << bit;
            let shown = view(flag, 0);
            assert_eq!(shown_by(&shown).flags.len(), 1, "{flag:#x}");
            let stops = PRINTER_NOT_READY.iter().any(|(f, _)| *f == flag);
            let status = status_of(&shown);
            assert_eq!(status.source, StatusSource::WindowsQueue);
            assert_eq!(status.reasons.len(), usize::from(stops), "{flag:#x}");
            // Never `yes`, whatever is set and whatever is not.
            let wanted = if stops { Ready::No } else { Ready::Unknown };
            assert_eq!(status.ready, wanted, "{flag:#x}");
        }
        assert_eq!(status_of(&view(0, 0)).ready, Ready::Unknown);
        assert_eq!(shown_by(&view((1 << FLAGS) - 1, 0)).flags.len(), FLAGS);
    }

    #[test]
    fn the_reasons_are_named_after_the_flags_and_each_is_said_once() {
        for (status, reason) in [
            (PRINTER_STATUS_PAUSED, StatusReason::QueuePaused),
            (PRINTER_STATUS_OFFLINE, StatusReason::QueueOffline),
            (PRINTER_STATUS_PAPER_OUT, StatusReason::QueuePaperOut),
            (PRINTER_STATUS_PAPER_JAM, StatusReason::QueuePaperJam),
            (PRINTER_STATUS_DOOR_OPEN, StatusReason::QueueDoorOpen),
            (PRINTER_STATUS_ERROR, StatusReason::QueueError),
            (
                PRINTER_STATUS_USER_INTERVENTION,
                StatusReason::QueueUserIntervention,
            ),
        ] {
            assert_eq!(status_of(&view(status, 0)).reasons, [reason]);
        }
        let offline = view(PRINTER_STATUS_OFFLINE, PRINTER_ATTRIBUTE_WORK_OFFLINE);
        assert_eq!(status_of(&offline).reasons, [StatusReason::QueueOffline]);
        assert_eq!(
            shown_by(&offline).flags,
            ["offline", "set to use the printer offline"]
        );
    }

    #[test]
    fn a_trouble_is_called_only_after_it_has_lasted() {
        let tenth = Duration::from_millis(100);
        for (status, code) in [
            (JOB_STATUS_ERROR, reason::QUEUE_ERROR),
            (JOB_STATUS_BLOCKED_DEVQ, reason::QUEUE_ERROR),
            (JOB_STATUS_OFFLINE, reason::QUEUE_OFFLINE),
            (JOB_STATUS_PAPEROUT, reason::QUEUE_PAPER_OUT),
            (
                JOB_STATUS_USER_INTERVENTION,
                reason::QUEUE_USER_INTERVENTION,
            ),
            // The plainest of several.
            (
                JOB_STATUS_ERROR | JOB_STATUS_PAPEROUT,
                reason::QUEUE_PAPER_OUT,
            ),
        ] {
            let shown = there(status | JOB_STATUS_PRINTING);
            let (looks, end) = watched(tenth, &vec![shown.clone(); 40]);
            assert_eq!((looks, end.queue), (11, QueueSeen::Stuck), "{status:#x}");
            assert_eq!(end.code, Some(code));
            let text = end.text.expect("a text");
            assert!(text.contains("for 1.0 s"), "{text}");
            assert!(text.contains(job_words(status)[0]), "{text}");
            // One look less, and nobody knows yet.
            let (_, end) = watched(tenth, &vec![shown; 10]);
            assert_eq!((end.queue, end.code), (QueueSeen::Waiting, None));
        }
    }

    #[test]
    fn a_trouble_that_goes_and_one_of_two_slow_looks_are_none() {
        let tenth = Duration::from_millis(100);
        let trouble = || vec![there(JOB_STATUS_PAPEROUT); 9];
        for between in [
            there(JOB_STATUS_PRINTING),
            JobLook::NotRead("it hangs".into()),
        ] {
            let looks = [trouble(), vec![between], trouble()].concat();
            assert_eq!(watched(tenth, &looks).1.queue, QueueSeen::Waiting);
        }
        let slow = Duration::from_secs(5);
        let looks = vec![there(JOB_STATUS_PAPEROUT); 3];
        assert_eq!(watched(slow, &looks[..2]).1.queue, QueueSeen::Waiting);
        assert_eq!(watched(slow, &looks).1.queue, QueueSeen::Stuck);
    }

    #[test]
    fn a_paused_job_waits_and_one_that_is_deleted_there_is_not_known() {
        let tenth = Duration::from_millis(100);
        let paused = vec![there(JOB_STATUS_PAUSED); 40];
        assert_eq!(watched(tenth, &paused).1.queue, QueueSeen::Waiting);
        let mut looks = vec![there(JOB_STATUS_DELETING | JOB_STATUS_ERROR); 40];
        assert_eq!(watched(tenth, &looks).1.queue, QueueSeen::Deleted);
        looks.push(JobLook::Gone);
        let (_, end) = watched(tenth, &looks);
        assert_eq!(end.queue, QueueSeen::Deleted);
        assert_eq!(end.outcome(), Outcome::AcceptedNotFinished);
    }

    #[test]
    fn a_job_that_left_the_queue_after_a_trouble_is_delivered() {
        let tenth = Duration::from_millis(100);
        for last in [
            JobLook::Gone,
            there(JOB_STATUS_PRINTED | JOB_STATUS_ERROR),
            there(JOB_STATUS_COMPLETE),
        ] {
            let looks = [vec![there(JOB_STATUS_PAPEROUT); 5], vec![last]].concat();
            assert_eq!(watched(tenth, &looks), (6, Watched::delivered()));
        }
    }

    #[test]
    fn a_fate_is_taken_once_and_only_a_deleted_job_keeps_it() {
        let fate = Fate::default();
        assert!(!fate.is_taken());
        assert!(fate.take());
        assert!(!fate.clone().take(), "it is one for all who ask");
        assert_eq!(fate.cancelled(), None);
        fate.settle(&Watched::delivered());
        assert!(!fate.is_taken());
        assert!(fate.take());
        let deleted = Watched::waiting(None).cancelled();
        fate.settle(&deleted);
        assert_eq!(fate.cancelled(), Some(deleted));
        assert!(!fate.take());
    }
}
