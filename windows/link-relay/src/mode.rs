//! The relay's modes and the two directions.

use std::fmt;
use std::time::Duration;

/// A direction of a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    /// Client (the gateway) → server (the tax service): requests.
    C2s,
    /// Server → client: answers.
    S2c,
}

impl Dir {
    /// Index into per-direction arrays.
    pub fn index(self) -> usize {
        match self {
            Dir::C2s => 0,
            Dir::S2c => 1,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Dir::C2s => "c2s",
            Dir::S2c => "s2c",
        }
    }
}

/// The longest `delay` accepted, in milliseconds (10 minutes).
pub const MAX_DELAY_MS: u64 = 600_000;

/// The most connections `cut-after` accepts to let through.
pub const MAX_CUT_AFTER: u64 = 1_000;

/// What the control port accepts.
pub const COMMANDS: &str =
    "pass | cut | cut-after <n> | mute-answers | mute-requests | hold | delay <ms> | status";

/// The relay's global mode. Applies at once to every open and every new connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Bytes relayed untouched both ways.
    Pass,
    /// Every open connection closed; new ones accepted and closed at once.
    Cut,
    /// Every open connection closed, as under `cut`; then this many more NEW connections are
    /// relayed as under `pass` (each accepted one takes one: the number counts down), and every
    /// later one is accepted and closed at once, as under `cut`. The connections it let through
    /// are relayed untouched until they end or the mode changes. The number is what is LEFT.
    CutAfter(u64),
    /// Requests relayed; answers read and dropped ("lost answer").
    MuteAnswers,
    /// Requests read and dropped; answers relayed ("lost request").
    MuteRequests,
    /// Both ways read and dropped, nothing closed; new connections get no upstream.
    Hold,
    /// Every chunk passed on, in order, no earlier than this many milliseconds after it was read.
    Delay(u64),
}

impl Mode {
    /// A mode command: `pass`, `cut`, `cut-after <n>`, `mute-answers`, `mute-requests`, `hold`,
    /// `delay <ms>`.
    pub fn parse(command: &str) -> Result<Self, String> {
        let words: Vec<&str> = command.split_whitespace().collect();
        match words.as_slice() {
            ["pass"] => Ok(Mode::Pass),
            ["cut"] => Ok(Mode::Cut),
            ["cut-after", n] => n
                .parse::<u64>()
                .ok()
                .filter(|n| (1..=MAX_CUT_AFTER).contains(n))
                .map(Mode::CutAfter)
                .ok_or_else(|| {
                    format!("cut-after {n}: a whole number of connections, 1..{MAX_CUT_AFTER}")
                }),
            ["cut-after"] => Err(
                "cut-after needs a number of connections to let through, e.g. `cut-after 1`"
                    .to_owned(),
            ),
            ["mute-answers"] => Ok(Mode::MuteAnswers),
            ["mute-requests"] => Ok(Mode::MuteRequests),
            ["hold"] => Ok(Mode::Hold),
            ["delay", ms] => ms
                .parse::<u64>()
                .ok()
                .filter(|ms| (1..=MAX_DELAY_MS).contains(ms))
                .map(Mode::Delay)
                .ok_or_else(|| {
                    format!("delay {ms}: a whole number of milliseconds, 1..{MAX_DELAY_MS}")
                }),
            ["delay"] => Err("delay needs a number of milliseconds, e.g. `delay 1500`".to_owned()),
            _ => Err(format!("unknown command {command:?}; expected {COMMANDS}")),
        }
    }

    /// The mode's name as `status` reports it (`delay` without its milliseconds, `cut-after`
    /// without its count).
    pub fn name(self) -> &'static str {
        match self {
            Mode::Pass => "pass",
            Mode::Cut => "cut",
            Mode::CutAfter(_) => "cut-after",
            Mode::MuteAnswers => "mute-answers",
            Mode::MuteRequests => "mute-requests",
            Mode::Hold => "hold",
            Mode::Delay(_) => "delay",
        }
    }

    /// How long a chunk read now waits before it may be passed on.
    pub fn delay(self) -> Duration {
        match self {
            Mode::Delay(ms) => Duration::from_millis(ms),
            _ => Duration::ZERO,
        }
    }

    /// Whether a chunk of `dir` that is due now is passed on (`false`: dropped, or — under
    /// `cut` — its connection is being closed). Under `cut-after` every connection still open
    /// is one it let through: relayed untouched.
    pub fn forwards(self, dir: Dir) -> bool {
        match self {
            Mode::Pass | Mode::Delay(_) | Mode::CutAfter(_) => true,
            Mode::MuteAnswers => dir == Dir::C2s,
            Mode::MuteRequests => dir == Dir::S2c,
            Mode::Hold | Mode::Cut => false,
        }
    }

    /// The modes in which bytes are read and thrown away.
    pub fn drops_bytes(self) -> bool {
        matches!(self, Mode::MuteAnswers | Mode::MuteRequests | Mode::Hold)
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Mode::Delay(ms) => write!(f, "delay {ms}ms"),
            Mode::CutAfter(left) => write!(f, "cut-after ({left} left)"),
            other => f.write_str(other.name()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_mode_and_refuses_the_rest() {
        assert_eq!(Mode::parse("pass"), Ok(Mode::Pass));
        assert_eq!(Mode::parse(" cut "), Ok(Mode::Cut));
        assert_eq!(Mode::parse("mute-answers"), Ok(Mode::MuteAnswers));
        assert_eq!(Mode::parse("mute-requests"), Ok(Mode::MuteRequests));
        assert_eq!(Mode::parse("hold"), Ok(Mode::Hold));
        assert_eq!(Mode::parse("delay 1500"), Ok(Mode::Delay(1500)));
        assert_eq!(Mode::parse("delay  1"), Ok(Mode::Delay(1)));
        assert_eq!(Mode::parse("delay 600000"), Ok(Mode::Delay(600_000)));
        assert_eq!(Mode::parse("cut-after 1"), Ok(Mode::CutAfter(1)));
        assert_eq!(Mode::parse(" cut-after  3 "), Ok(Mode::CutAfter(3)));
        assert_eq!(Mode::parse("cut-after 1000"), Ok(Mode::CutAfter(1_000)));
        for bad in [
            "cut-after",
            "cut-after 0",
            "cut-after -1",
            "cut-after 1.5",
            "cut-after x",
            "cut-after 1001",
            "cut-after 1 2",
            "cut after 1",
        ] {
            assert!(Mode::parse(bad).is_err(), "{bad:?} was accepted");
        }
        for bad in [
            "",
            "PASS",
            "pass now",
            "delay",
            "delay 0",
            "delay -5",
            "delay 1.5",
            "delay 600001",
            "delay 10 20",
            "status please",
        ] {
            assert!(Mode::parse(bad).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn which_direction_each_mode_passes_on() {
        use Dir::{C2s, S2c};
        let table = [
            (Mode::Pass, true, true),
            (Mode::Delay(5), true, true),
            (Mode::MuteAnswers, true, false),
            (Mode::MuteRequests, false, true),
            (Mode::Hold, false, false),
            (Mode::Cut, false, false),
            (Mode::CutAfter(1), true, true),
            (Mode::CutAfter(0), true, true),
        ];
        for (mode, c2s, s2c) in table {
            assert_eq!(mode.forwards(C2s), c2s, "{mode} c2s");
            assert_eq!(mode.forwards(S2c), s2c, "{mode} s2c");
        }
        let dropping: Vec<Mode> = table
            .iter()
            .map(|row| row.0)
            .filter(|m| m.drops_bytes())
            .collect();
        assert_eq!(
            dropping,
            [Mode::MuteAnswers, Mode::MuteRequests, Mode::Hold]
        );
        assert_eq!(Mode::Delay(250).to_string(), "delay 250ms");
        assert_eq!(Mode::Delay(250).delay(), Duration::from_millis(250));
        assert_eq!(Mode::Pass.delay(), Duration::ZERO);
        assert_eq!(Mode::CutAfter(2).delay(), Duration::ZERO);
        assert_eq!(Mode::CutAfter(2).name(), "cut-after");
        assert_eq!(Mode::CutAfter(2).to_string(), "cut-after (2 left)");
    }
}
