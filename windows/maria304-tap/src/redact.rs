//! Passwords, hidden in the SPOOL copy of the bytes.
//!
//! Two commands carry one (`rust/maria304_driver/src/protocol/commands.rs`):
//!
//! * `UPAS<10-character password><cashier id>` — the cashier's login (protocol §5.1,
//!   `Command::Upas`). The ten bytes after `UPAS` are written as `*`.
//! * `SVSL<mode>[<password>]` — the virtual system-key position (`Command::Svsl`). The driver
//!   reads one mode character and then "the first 4 characters" as the password, ignores the
//!   rest, and never uses the password; no test or document in the repository shows an `SVSL`
//!   with one. Its end is therefore not known, and the WHOLE payload after `SVSL` is written as
//!   `*` (mode included) — except the frame's length byte (below).
//!
//! On the wire a command is a frame: `0xFD <payload> <len = payload + 1> 0xFE [crc16]`. Two
//! more rules keep a password from being given away:
//!
//! * **The two bytes after a hidden frame's `0xFE` are ALWAYS written as `*`.** When the frame
//!   carries a CRC they are the CRC — a 16-bit function of the frame, password included; for a
//!   4-digit password (10 000 candidates) it practically IS the password. When it carries none
//!   they are the start of whatever follows: hiding them costs that frame's first two bytes in
//!   the spool, never a secret. The scanner does not try to know whether CRC is on: a wrong
//!   guess either way gave a password away (a CRC starting with `0xFD` taken for the next frame,
//!   or the next frame's start hidden so a retried `UPAS` was not seen). On TCP the client sends
//!   `CSIN1` (CRC on) at every connect, so normally the two bytes are the CRC.
//! * **Hidden bytes are still read.** The command matcher sees the ORIGINAL value of every byte,
//!   the two hidden ones included, so a password frame starting right after a hidden frame is
//!   recognised and hidden too.
//!
//! The length byte is a count, not a secret. While a whole `SVSL` payload is hidden, a byte
//! whose value equals its own position + 1 and is below `0x20` is left as it is — it is the
//! length byte if `0xFE` follows, and a control character is never a password character. So the
//! frame stays readable in the spool (`frames` shows it as `redacted`).
//!
//! The scanner runs on the forwarding thread over a COPY, after the original bytes have been
//! sent on, so the device always gets the real bytes. Its only memory is a tiny state, so a
//! command, its password or the bytes after it may be split across reads at any byte. One
//! scanner per direction per connection.
//!
//! A `0xFE` ends a password early: it is the frame's end marker and can never be a payload byte
//! (the codec turns payload `0xFE`/`0xFF` into spaces), so a short, malformed `UPAS` does not
//! swallow the next frame.

/// The login command.
pub const UPAS: [u8; 4] = *b"UPAS";
/// The system-key command; its whole payload is hidden.
pub const SVSL: [u8; 4] = *b"SVSL";
/// The `UPAS` password's length in bytes (ASCII).
pub const PASSWORD_LEN: u8 = 10;
/// What each hidden byte becomes in the spool.
pub const MASK: u8 = b'*';
/// How many bytes after a hidden frame's end are hidden (its CRC, when it has one).
pub const AFTER_FRAME: u8 = 2;
const FRAME_START: u8 = 0xFD;
const FRAME_END: u8 = 0xFE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Outside the frames of interest: waiting for a frame start.
    Idle,
    /// After `0xFD`: the first `len` bytes of the command so far.
    Command { len: u8, bytes: [u8; 4] },
    /// Inside a `UPAS` password; `left` bytes still to hide.
    Password { left: u8 },
    /// After a `UPAS` password, until the end of its frame.
    ToFrameEnd,
    /// Inside a `SVSL` payload, all of it hidden; `index` is the next byte's position in the
    /// payload (`S`, `V`, `S`, `L` are 0..=3).
    WholePayload { index: u8 },
}

/// The password scanner for one direction of one connection.
#[derive(Debug, Clone)]
pub struct Redactor {
    state: State,
    /// Bytes still to hide after the end of a hidden frame.
    after_frame: u8,
}

impl Default for Redactor {
    fn default() -> Self {
        Self::new()
    }
}

/// The state after a byte that may start a frame.
fn idle_or_start(byte: u8) -> State {
    if byte == FRAME_START {
        State::Command {
            len: 0,
            bytes: [0; 4],
        }
    } else {
        State::Idle
    }
}

impl Redactor {
    pub fn new() -> Self {
        Self {
            state: State::Idle,
            after_frame: 0,
        }
    }

    /// Hide every password byte, and the two bytes after a frame that carried one, in `bytes`
    /// — the next piece of the stream, in place.
    pub fn redact(&mut self, bytes: &mut [u8]) {
        for byte in bytes.iter_mut() {
            let hide_after_frame = self.after_frame > 0;
            if hide_after_frame {
                self.after_frame -= 1;
            }
            // The matcher reads the original byte, hidden or not.
            self.state = self.next(byte);
            if hide_after_frame {
                *byte = MASK;
            }
        }
    }

    /// The end of a hidden frame: hide what follows it.
    fn frame_ended(&mut self) -> State {
        self.after_frame = AFTER_FRAME;
        State::Idle
    }

    fn next(&mut self, byte: &mut u8) -> State {
        let b = *byte;
        match self.state {
            State::Idle => idle_or_start(b),
            State::Command { len, mut bytes } => {
                bytes[usize::from(len)] = b;
                let len = len + 1;
                let seen = &bytes[..usize::from(len)];
                if len == 4 {
                    match bytes {
                        UPAS => State::Password { left: PASSWORD_LEN },
                        SVSL => State::WholePayload { index: 4 },
                        _ => idle_or_start(b),
                    }
                } else if [UPAS, SVSL].iter().any(|command| command.starts_with(seen)) {
                    State::Command { len, bytes }
                } else {
                    idle_or_start(b)
                }
            }
            State::Password { left } => {
                if b == FRAME_END {
                    self.frame_ended()
                } else {
                    *byte = MASK;
                    if left > 1 {
                        State::Password { left: left - 1 }
                    } else {
                        State::ToFrameEnd
                    }
                }
            }
            State::ToFrameEnd => {
                if b == FRAME_END {
                    self.frame_ended()
                } else {
                    State::ToFrameEnd
                }
            }
            State::WholePayload { index } => {
                if b == FRAME_END {
                    self.frame_ended()
                } else {
                    // The length byte (a count below 0x20 equal to its position + 1) stays.
                    let length_byte = b < 0x20 && u16::from(b) == u16::from(index) + 1;
                    if !length_byte {
                        *byte = MASK;
                    }
                    State::WholePayload {
                        index: index.saturating_add(1),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redacted(bytes: &[u8]) -> Vec<u8> {
        let mut copy = bytes.to_vec();
        Redactor::new().redact(&mut copy);
        copy
    }

    #[test]
    fn hides_exactly_the_ten_bytes_after_upas() {
        assert_eq!(
            redacted(b"\xFDUPAS1234567890Cashier\x16\xFE"),
            b"\xFDUPAS**********Cashier\x16\xFE".to_vec()
        );
    }

    #[test]
    fn upas_without_a_frame_start_is_left_alone() {
        assert_eq!(redacted(b"xUPAS1234567890"), b"xUPAS1234567890".to_vec());
    }

    #[test]
    fn a_frame_end_stops_a_short_password() {
        assert_eq!(
            redacted(b"\xFDUPAS12\x08\xFE\x12\x34\xFDDONE\x05\xFE"),
            b"\xFDUPAS***\xFE**\xFDDONE\x05\xFE".to_vec()
        );
    }

    #[test]
    fn a_repeated_frame_start_restarts_the_command() {
        assert_eq!(
            redacted(b"\xFD\xFDUPAS1234567890"),
            b"\xFD\xFDUPAS**********".to_vec()
        );
    }

    #[test]
    fn the_whole_svsl_payload_is_hidden_but_its_length_byte() {
        // Payload "SVSL1QzXw" is 9 bytes: the length byte is 10 (0x0A).
        assert_eq!(
            redacted(b"\xFDSVSL1QzXw\x0A\xFE\x12\x34\xFDDONE\x05\xFE"),
            b"\xFDSVSL*****\x0A\xFE**\xFDDONE\x05\xFE".to_vec()
        );
    }

    #[test]
    fn the_two_bytes_after_a_hidden_frame_are_hidden_even_when_they_start_with_0xfd() {
        assert_eq!(
            redacted(b"\xFDSVSL4\x06\xFE\xFD\x12\xFDCONF\x05\xFE\x34\x56"),
            b"\xFDSVSL*\x06\xFE**\xFDCONF\x05\xFE\x34\x56".to_vec()
        );
    }

    #[test]
    fn a_login_right_after_a_hidden_frame_without_crc_is_still_seen() {
        // No CRC: the two hidden bytes are the next frame's start — still read by the matcher.
        assert_eq!(
            redacted(b"\xFDSVSL4\x06\xFE\xFDUPAS1234567890A\x10\xFE"),
            b"\xFDSVSL*\x06\xFE**PAS**********A\x10\xFE".to_vec()
        );
    }
}
