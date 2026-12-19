//! Replay, and the counter that orders releases (design §9.4): a pure comparison of a
//! manifest's `serial` with this PC's floors, and the release tool's rule for the next serial.
//!
//! Releases are ordered by `serial` and by nothing else — `kit` and `issued_at` are compared
//! nowhere, and no clock is read. Two floors, neither in a journal: the **stored** one (the last
//! accepted manifest of the channel, verified again by whoever reads it, with its bytes'
//! SHA-256) and the **compiled-in** one (the last serial published for the channel before the
//! build was made). The manifest is compared with the higher of the two.

use crate::kit::SERIAL_MAX;

/// The compiled-in floors: per channel, the last serial published before this build was made.
/// Empty — no kit has been released on any channel yet; the release that first ships a build
/// to a channel writes its line here.
pub const COMPILED_FLOORS: &[(&str, u64)] = &[];

/// The compiled-in floor of `channel` in `table`, if the build carries one.
pub fn compiled_floor(table: &[(&str, u64)], channel: &str) -> Option<u64> {
    table
        .iter()
        .find(|(name, _)| *name == channel)
        .map(|(_, serial)| *serial)
}

/// The stored floor: the last accepted manifest of the channel — its serial and its bytes'
/// SHA-256.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredFloor {
    pub serial: u64,
    pub sha256: [u8; 32],
}

/// What a manifest's serial is, against the floors (§9.4's table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerialVerdict {
    /// Above every floor (or no floor, or exactly the compiled-in one): a release to act on.
    New,
    /// The stored manifest itself (equal serial, the same bytes): nothing to do.
    Same,
    /// Below the floor: refused, `older than accepted`.
    Older { floor: u64 },
    /// The stored serial with other bytes: two different manifests under one serial — a
    /// release mistake or an attack, never a release.
    Conflict,
}

/// §9.4: against the higher of the two floors. Equal to the stored floor, the bytes decide;
/// equal to the compiled-in floor (higher than any stored one), it is the release the build
/// was made after, and is taken.
pub fn compare(
    serial: u64,
    sha256: [u8; 32],
    stored: Option<StoredFloor>,
    compiled: Option<u64>,
) -> SerialVerdict {
    let compiled_rules = match (stored, compiled) {
        (Some(stored), Some(compiled)) => compiled > stored.serial,
        (None, Some(_)) => true,
        (_, None) => false,
    };
    if compiled_rules {
        let floor = compiled.unwrap_or_default();
        return if serial < floor {
            SerialVerdict::Older { floor }
        } else {
            SerialVerdict::New
        };
    }
    match stored {
        None => SerialVerdict::New,
        Some(stored) if serial < stored.serial => SerialVerdict::Older {
            floor: stored.serial,
        },
        Some(stored) if serial == stored.serial => {
            if sha256 == stored.sha256 {
                SerialVerdict::Same
            } else {
                SerialVerdict::Conflict
            }
        }
        Some(_) => SerialVerdict::New,
    }
}

/// The largest jump the release tool makes when forced (§9.4).
pub const MAX_FORCED_JUMP: u64 = 1_000_000;

/// The release tool never writes a serial above this: a million below the top of the range,
/// so that even our own mistaken jump leaves room to continue from (§9.4).
pub const SERIAL_CEILING: u64 = SERIAL_MAX - MAX_FORCED_JUMP;

/// The release tool's next serial for a channel whose last published manifest had `previous`
/// (`None`: the channel's first release). Exactly one above the last — unless `force`, which
/// allows a larger step, never a step back, never more than [`MAX_FORCED_JUMP`]. Forced or not,
/// never above [`SERIAL_CEILING`].
pub fn next_serial(
    previous: Option<u64>,
    requested: Option<u64>,
    force: bool,
) -> Result<u64, String> {
    let last = previous.unwrap_or(0);
    let next = match requested {
        None => last + 1,
        Some(n) if !force && n != last + 1 => {
            return Err(format!(
                "serial {n} is not one above the last published ({last}); a deliberate jump \
                 needs --force"
            ))
        }
        Some(n) if n <= last => {
            return Err(format!(
                "serial {n} is not above the last published ({last}); a release never goes back"
            ))
        }
        Some(n) if n - last > MAX_FORCED_JUMP => {
            return Err(format!(
                "serial {n} jumps {} above the last published ({last}); at most {MAX_FORCED_JUMP}",
                n - last
            ))
        }
        Some(n) => n,
    };
    if next > SERIAL_CEILING {
        return Err(format!(
            "serial {next} is near the top of the range; the release tool stops at \
             {SERIAL_CEILING}"
        ));
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: [u8; 32] = [0xaa; 32];
    const B: [u8; 32] = [0xbb; 32];

    fn stored(serial: u64) -> Option<StoredFloor> {
        Some(StoredFloor { serial, sha256: A })
    }

    /// §9.4's table against the stored floor: lower, equal and identical, equal and different,
    /// one more, two more.
    #[test]
    fn the_serial_table_against_the_stored_floor() {
        assert_eq!(
            compare(39, A, stored(40), None),
            SerialVerdict::Older { floor: 40 }
        );
        assert_eq!(
            compare(1, A, stored(40), None),
            SerialVerdict::Older { floor: 40 }
        );
        assert_eq!(compare(40, A, stored(40), None), SerialVerdict::Same);
        assert_eq!(compare(40, B, stored(40), None), SerialVerdict::Conflict);
        assert_eq!(compare(41, A, stored(40), None), SerialVerdict::New);
        assert_eq!(compare(41, B, stored(40), None), SerialVerdict::New);
        assert_eq!(compare(42, B, stored(40), None), SerialVerdict::New);
    }

    /// No floor at all: anything is new.
    #[test]
    fn with_no_floor_every_serial_is_new() {
        assert_eq!(compare(1, A, None, None), SerialVerdict::New);
        assert_eq!(compare(SERIAL_MAX, A, None, None), SerialVerdict::New);
    }

    /// The compiled-in floor alone: below refused, equal and above taken (there are no stored
    /// bytes to compare an equal serial with).
    #[test]
    fn the_compiled_in_floor_alone() {
        assert_eq!(
            compare(39, A, None, Some(40)),
            SerialVerdict::Older { floor: 40 }
        );
        assert_eq!(compare(40, A, None, Some(40)), SerialVerdict::New);
        assert_eq!(compare(41, A, None, Some(40)), SerialVerdict::New);
    }

    /// The higher floor rules: a compiled-in floor above the stored one refuses what the stored
    /// one would take — a PC that lost its files, or was walked back, cannot go below it.
    #[test]
    fn the_higher_of_the_two_floors_rules() {
        // Compiled-in higher.
        assert_eq!(
            compare(45, B, stored(40), Some(50)),
            SerialVerdict::Older { floor: 50 }
        );
        assert_eq!(
            compare(40, A, stored(40), Some(50)),
            SerialVerdict::Older { floor: 50 }
        );
        assert_eq!(compare(50, B, stored(40), Some(50)), SerialVerdict::New);
        assert_eq!(compare(51, B, stored(40), Some(50)), SerialVerdict::New);
        // Stored higher: the stored one rules, bytes included.
        assert_eq!(
            compare(45, B, stored(60), Some(50)),
            SerialVerdict::Older { floor: 60 }
        );
        assert_eq!(compare(60, A, stored(60), Some(50)), SerialVerdict::Same);
        assert_eq!(
            compare(60, B, stored(60), Some(50)),
            SerialVerdict::Conflict
        );
        assert_eq!(compare(61, B, stored(60), Some(50)), SerialVerdict::New);
        // Equal floors: the stored one (it knows the bytes).
        assert_eq!(compare(50, A, stored(50), Some(50)), SerialVerdict::Same);
        assert_eq!(
            compare(50, B, stored(50), Some(50)),
            SerialVerdict::Conflict
        );
        assert_eq!(
            compare(49, A, stored(50), Some(50)),
            SerialVerdict::Older { floor: 50 }
        );
    }

    #[test]
    fn the_compiled_in_floor_is_looked_up_by_channel() {
        let table = [("pilot", 41), ("production", 7)];
        assert_eq!(compiled_floor(&table, "pilot"), Some(41));
        assert_eq!(compiled_floor(&table, "production"), Some(7));
        assert_eq!(compiled_floor(&table, "test"), None);
        assert_eq!(compiled_floor(&[], "pilot"), None);
        assert_eq!(compiled_floor(COMPILED_FLOORS, "pilot"), None);
    }

    /// The release tool: exactly one above the last; the first release of a channel is 1.
    #[test]
    fn the_next_serial_is_exactly_one_above_the_last() {
        assert_eq!(next_serial(Some(40), None, false), Ok(41));
        assert_eq!(next_serial(None, None, false), Ok(1));
        assert_eq!(next_serial(Some(40), Some(41), false), Ok(41));
        assert_eq!(next_serial(Some(40), Some(41), true), Ok(41));
        for (n, shown) in [(42, "42"), (40, "40"), (39, "39"), (1_000_040, "1000040")] {
            let why = next_serial(Some(40), Some(n), false).unwrap_err();
            assert!(
                why.starts_with(&format!("serial {shown} is not one above")),
                "{why}"
            );
        }
    }

    /// Forced: a larger step up to a million, never back, never further.
    #[test]
    fn a_forced_jump_is_at_most_a_million_and_never_back() {
        assert_eq!(next_serial(Some(40), Some(42), true), Ok(42));
        assert_eq!(next_serial(Some(40), Some(1_000_040), true), Ok(1_000_040));
        assert!(next_serial(Some(40), Some(1_000_041), true)
            .unwrap_err()
            .contains("jumps 1000001 above the last published (40); at most 1000000"));
        assert_eq!(next_serial(None, Some(1_000_000), true), Ok(1_000_000));
        assert!(next_serial(None, Some(1_000_001), true).is_err());
        for back in [40, 39, 0] {
            assert!(next_serial(Some(40), Some(back), true)
                .unwrap_err()
                .contains("is not above the last published"));
        }
    }

    /// Never near the top: the ceiling itself is written, one more is refused, forced or not.
    #[test]
    fn the_release_tool_never_goes_near_the_top_of_the_range() {
        assert_eq!(SERIAL_CEILING, 9_007_199_253_740_991);
        assert_eq!(
            next_serial(Some(SERIAL_CEILING - 1), None, false),
            Ok(SERIAL_CEILING)
        );
        for (previous, requested, force) in [
            (Some(SERIAL_CEILING), None, false),
            (Some(SERIAL_CEILING), Some(SERIAL_CEILING + 1), false),
            (Some(SERIAL_CEILING - 5), Some(SERIAL_CEILING + 1), true),
        ] {
            assert!(next_serial(previous, requested, force)
                .unwrap_err()
                .contains("is near the top of the range"));
        }
    }
}
