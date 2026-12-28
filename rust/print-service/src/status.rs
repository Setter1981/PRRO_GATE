//! Whether a printer can print now ([`Status`]): the questions it is asked (`DLE EOT` 1 to 4) and
//! what its answers mean, and the port status of a USB printer. How a question is sent and an answer
//! read is each connection's own ([`crate::serial`], [`crate::device`]).
//!
//! The bits are written from memory of Epson's description of `DLE EOT`; that they mean this on a
//! real printer is on the list "To check on paper" in docs/operations/print-service.md.

use std::time::{Duration, Instant};

use print_contract::v2::{Ready, Status, StatusQuery, StatusReason, StatusSource};

/// What one job or look asks its printer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ask {
    pub query: StatusQuery,
    /// A job is sent only when the printer, asked just before it, is not known to be out of order.
    pub before_job: bool,
}

/// How long the printer has for one answer, the question's own way to it included.
pub const ANSWER: Duration = Duration::from_millis(500);

/// One bit of an answer, or two that are set together: which, what Epson calls it, and what the
/// caller is told.
struct Bit(u8, &'static str, Option<StatusReason>);

/// The four answers, each by its question.
const ANSWERS: [&[Bit]; 4] = [
    // DLE EOT 1: the printer.
    &[
        Bit(0x04, "the drawer's connector pin 3 is high", None),
        Bit(0x08, "offline", Some(StatusReason::Offline)),
        Bit(0x20, "it waits to be brought online", None),
        Bit(0x40, "the feed button is pressed", None),
    ],
    // DLE EOT 2: why it is offline.
    &[
        Bit(0x04, "the cover is open", Some(StatusReason::CoverOpen)),
        Bit(0x08, "the feed button feeds paper", None),
        Bit(
            0x20,
            "printing stopped: no paper",
            Some(StatusReason::PaperOut),
        ),
        Bit(0x40, "an error", Some(StatusReason::Error)),
    ],
    // DLE EOT 3: the error.
    &[
        Bit(
            0x04,
            "an error that can be cleared",
            Some(StatusReason::Error),
        ),
        Bit(
            0x08,
            "an error of the cutter",
            Some(StatusReason::CutterError),
        ),
        Bit(
            0x20,
            "an error that cannot be cleared",
            Some(StatusReason::Error),
        ),
        Bit(
            0x40,
            "an error that ends by itself",
            Some(StatusReason::Error),
        ),
    ],
    // DLE EOT 4: the roll's two sensors.
    &[
        Bit(
            0x0C,
            "the paper is near its end",
            Some(StatusReason::PaperLow),
        ),
        Bit(0x60, "no paper", Some(StatusReason::PaperOut)),
    ],
];

/// The bits every answer has the same: 0 is off, 1 and 4 are on, 7 is off.
const FIXED: (u8, u8) = (0b1001_0011, 0b0001_0010);

/// When the last question was asked of a link that is in doubt: one that owes an answer. `None`: it
/// owes none. Whoever asks sets it before each question, and takes it away when all were answered.
pub type Doubt = Option<Instant>;

/// The quiet window. Nothing in an answer says which question it is to, so a link in doubt is asked
/// again only when nothing has come from it for as long as an answer may take, and no sooner than twice
/// that after the question it owes the answer to. What comes until then is thrown away.
///
/// An answer that comes later than one second after its question may be taken for a later question's:
/// this much is not kept out, and docs/operations/print-service.md says so.
#[derive(Debug)]
pub struct Quiet {
    not_before: Instant,
    end: Instant,
}

impl Quiet {
    /// The window of a link whose last question was `asked` then. A printer that never stops sending
    /// is waited for no longer than four answers may take, nor beyond the `deadline`.
    pub fn after(asked: Instant, deadline: Instant) -> Quiet {
        Quiet {
            not_before: asked + 2 * ANSWER,
            end: deadline.min(Instant::now() + 4 * ANSWER),
        }
    }

    /// Until when nothing may come, from now on. `None`: there is no time left for that.
    pub fn until(&self) -> Option<Instant> {
        let until = self.not_before.max(Instant::now() + ANSWER);
        (until <= self.end).then_some(until)
    }
}

/// What the answers came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub status: Status,
    /// In words.
    pub text: String,
}

/// The questions, one at a time, and the answers so far. What the printer has sent before a question
/// is thrown away: it is no answer to it. The first answer that does not come ends the questions, and
/// what the others said is not told: `yes` and `no` are said by four answers or not at all.
#[derive(Debug, Default)]
pub struct Dialogue {
    answers: Vec<u8>,
    /// Why there are no four answers.
    broken: Option<String>,
}

impl Dialogue {
    /// The printer cannot be asked now, and why.
    pub fn stop(&mut self, why: &str) {
        self.broken = Some(why.into());
    }

    /// Whether every question was answered: the link owes nothing.
    pub fn is_whole(&self) -> bool {
        self.answers.len() == ANSWERS.len()
    }

    /// The next question.
    pub fn question(&self) -> Option<[u8; 3]> {
        let n = self.answers.len() as u8 + 1;
        (self.broken.is_none() && self.answers.len() < ANSWERS.len()).then_some([0x10, 0x04, n])
    }

    /// The printer's answer to that question; `None`: there was none in time.
    pub fn heard(&mut self, answer: Option<u8>) {
        let n = self.answers.len() + 1;
        match answer {
            Some(a) if a & FIXED.0 == FIXED.1 => self.answers.push(a),
            Some(a) => {
                self.broken = Some(format!("{a:#04x} is no answer to DLE EOT {n}"));
            }
            None => {
                let ms = ANSWER.as_millis();
                self.broken = Some(format!("no answer to DLE EOT {n} within {ms} ms"));
            }
        }
    }

    pub fn end(self) -> Asked {
        if let Some(why) = self.broken {
            return Asked {
                status: Status {
                    ready: Ready::Unknown,
                    reasons: vec![StatusReason::NoAnswer],
                    source: StatusSource::PrinterAnswer,
                },
                text: format!("the printer, asked: {why}"),
            };
        }
        let said = self.answers.iter().zip(&ANSWERS);
        let bits: Vec<&Bit> = said
            .flat_map(|(a, bits)| bits.iter().filter(move |b| a & b.0 != 0))
            .collect();
        let mut reasons: Vec<StatusReason> = Vec::new();
        for reason in bits.iter().filter_map(|b| b.2) {
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
        let bad = reasons.iter().any(|r| *r != StatusReason::PaperLow);
        let words: Vec<&str> = bits.iter().map(|b| b.1).collect();
        let text = if words.is_empty() {
            "the printer answers that it is ready".to_string()
        } else {
            format!("the printer, asked: {}", words.join(", "))
        };
        Asked {
            status: Status {
                ready: if bad { Ready::No } else { Ready::Yes },
                reasons,
                source: StatusSource::PrinterAnswer,
            },
            text,
        }
    }
}

/// What the port status of a USB printer says, and the same in words. It is the byte that the USB
/// printer class has for this (`GET_PORT_STATUS`), written from memory as the answers above: bit 5 is
/// on when there is no paper; bits 4 and 3 are on when the printer is selected and has no error.
pub fn by_port_status(byte: u8) -> (Status, String) {
    let shown = [
        (byte & 0x20 != 0, "no paper", StatusReason::PaperOut),
        (byte & 0x10 == 0, "not selected", StatusReason::Offline),
        (byte & 0x08 == 0, "an error", StatusReason::Error),
    ];
    let wrong: Vec<_> = shown.into_iter().filter(|s| s.0).collect();
    let words: Vec<&str> = wrong.iter().map(|s| s.1).collect();
    let (ready, words) = if wrong.is_empty() {
        (Ready::Yes, "nothing is wrong".to_string())
    } else {
        (Ready::No, words.join(", "))
    };
    let status = Status {
        ready,
        reasons: wrong.iter().map(|s| s.2).collect(),
        source: StatusSource::UsbPortStatus,
    };
    (status, format!("its port status ({byte:#04x}): {words}"))
}

/// Nobody could be asked.
pub fn unknown() -> Status {
    Status {
        ready: Ready::Unknown,
        reasons: Vec::new(),
        source: StatusSource::None,
    }
}

/// The connection itself says that the printer cannot be printed to.
pub(crate) fn by_the_connection(why: StatusReason) -> Status {
    Status {
        ready: Ready::No,
        reasons: vec![why],
        source: StatusSource::PortSignal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use StatusReason::*;

    /// The answers of a printer that is well.
    const WELL: [u8; 4] = [0x12; 4];

    fn told(answers: &[Option<u8>]) -> Asked {
        let mut d = Dialogue::default();
        for (n, a) in (1u8..).zip(answers) {
            assert_eq!(d.question(), Some([0x10, 0x04, n]));
            assert!(!d.is_whole());
            d.heard(*a);
        }
        assert_eq!(d.question(), None);
        let whole =
            answers.len() == 4 && answers.iter().all(|a| a.is_some_and(|a| a & 0x93 == 0x12));
        assert_eq!(d.is_whole(), whole);
        d.end()
    }

    /// Every bit alone, and what comes of it.
    #[test]
    fn the_bits_mean_what_epsons_table_says() {
        for (n, mask, want) in [
            (1, 0x04, vec![]),
            (1, 0x08, vec![Offline]),
            (1, 0x20, vec![]),
            (1, 0x40, vec![]),
            (2, 0x04, vec![CoverOpen]),
            (2, 0x08, vec![]),
            (2, 0x20, vec![PaperOut]),
            (2, 0x40, vec![Error]),
            (3, 0x04, vec![Error]),
            (3, 0x08, vec![CutterError]),
            (3, 0x20, vec![Error]),
            (3, 0x40, vec![Error]),
            (4, 0x0C, vec![PaperLow]),
            (4, 0x60, vec![PaperOut]),
            (4, 0x6C, vec![PaperLow, PaperOut]),
        ] {
            let mut answers = WELL;
            answers[n - 1] |= mask;
            let asked = told(&answers.map(Some));
            let well = want.iter().all(|r| *r == PaperLow);
            let ready = if well { Ready::Yes } else { Ready::No };
            let status = Status {
                ready,
                reasons: want,
                source: StatusSource::PrinterAnswer,
            };
            assert_eq!(asked.status, status, "{n} {mask:#x}");
        }
        let asked = told(&[0x1A, 0x36, 0x1A, 0x72].map(Some));
        assert_eq!(
            asked.status.reasons,
            [Offline, CoverOpen, PaperOut, CutterError]
        );
        assert_eq!(
            asked.text,
            "the printer, asked: offline, the cover is open, printing stopped: no paper, an error \
             of the cutter, no paper"
        );
    }

    #[test]
    fn the_bits_of_a_usb_printers_port_mean_what_its_class_says() {
        for (byte, want, words) in [
            (0x18, vec![], "nothing is wrong"),
            // The bits that mean nothing.
            (0xDF, vec![], "nothing is wrong"),
            (0x38, vec![PaperOut], "no paper"),
            (0x08, vec![Offline], "not selected"),
            (0x10, vec![Error], "an error"),
            (
                0x20,
                vec![PaperOut, Offline, Error],
                "no paper, not selected, an error",
            ),
        ] {
            let (status, text) = by_port_status(byte);
            let ready = if want.is_empty() {
                Ready::Yes
            } else {
                Ready::No
            };
            assert_eq!(status.ready, ready, "{byte:#x}");
            assert_eq!(status.reasons, want, "{byte:#x}");
            assert_eq!(status.source, StatusSource::UsbPortStatus);
            assert_eq!(text, format!("its port status ({byte:#04x}): {words}"));
        }
    }

    /// Neither ready nor not ready, whatever it had said before.
    #[test]
    fn a_printer_that_does_not_answer_is_not_called_ready() {
        for answers in [
            vec![None],
            vec![Some(0x12), None],
            vec![Some(0x1A), None],
            vec![Some(0x12), Some(0x32), Some(0x12), None],
            vec![Some(0x12), Some(0x12), Some(0xFF)],
            vec![Some(0x00)],
        ] {
            let asked = told(&answers);
            assert_eq!(asked.status.ready, Ready::Unknown, "{answers:?}");
            assert_eq!(asked.status.reasons, [NoAnswer]);
            assert_eq!(asked.status.source, StatusSource::PrinterAnswer);
        }
    }

    /// Nothing comes for as long as an answer may take, and until twice that after the last question.
    #[test]
    fn a_link_in_doubt_is_given_time_to_be_quiet() {
        let now = Instant::now();
        let far = now + Duration::from_secs(60);
        // A question of just now, whoever asked it did not wait for the answer.
        assert!(Quiet::after(now, far).until().unwrap() >= now + 2 * ANSWER);
        // One of long ago.
        let quiet = Quiet::after(now - 4 * ANSWER, far);
        assert!(quiet.until().unwrap() >= now + ANSWER);
        // No time for that.
        assert_eq!(Quiet::after(now, now + ANSWER).until(), None);
        // Not without end.
        assert!(quiet.end <= Instant::now() + 4 * ANSWER);
    }
}
