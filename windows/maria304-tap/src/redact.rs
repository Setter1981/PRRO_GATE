//! The cashier's password, hidden in the SPOOL copy of the bytes.
//!
//! The login command is `UPAS<10-character password><cashier id>` (protocol §5.1;
//! `rust/maria304_driver/src/protocol/commands.rs`, `Command::Upas`). On the wire it is a frame:
//! `0xFD 'U' 'P' 'A' 'S' p0 … p9 <cashier id> <len> 0xFE [crc]`. The scanner looks for the five
//! bytes `0xFD U P A S` and replaces the next ten bytes with `*`.
//!
//! It runs on the forwarding thread over a COPY, after the original bytes have been sent on,
//! so the device always gets the real password. Its only memory is a tiny state (how much of
//! the prefix was seen, how many password bytes are still to hide), so the command or its
//! password may be split across reads at any byte. One scanner per direction per connection.
//!
//! A `0xFE` ends the masking early: it is the frame's end marker and can never be a payload
//! byte (the codec turns payload `0xFE`/`0xFF` into spaces), so a short, malformed `UPAS`
//! does not swallow the next frame. The CRC of a redacted frame no longer verifies; the
//! offline reader reports it as `redacted`, not as damaged.

/// The bytes that start a login frame: the frame start and the command.
pub const UPAS_PREFIX: [u8; 5] = [0xFD, b'U', b'P', b'A', b'S'];
/// The password's length in bytes (ASCII).
pub const PASSWORD_LEN: u8 = 10;
/// What each password byte becomes in the spool.
pub const MASK: u8 = b'*';
const FRAME_END: u8 = 0xFE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Looking for the prefix; `matched` of its bytes seen so far (0..=4).
    Prefix { matched: u8 },
    /// Inside a password; `left` bytes still to hide.
    Masking { left: u8 },
}

/// The password scanner for one direction of one connection.
#[derive(Debug, Clone)]
pub struct Redactor {
    state: State,
}

impl Default for Redactor {
    fn default() -> Self {
        Self::new()
    }
}

impl Redactor {
    pub fn new() -> Self {
        Self {
            state: State::Prefix { matched: 0 },
        }
    }

    /// Hide every password byte in `bytes` (the next piece of the stream, in place).
    pub fn redact(&mut self, bytes: &mut [u8]) {
        for byte in bytes.iter_mut() {
            self.state = match self.state {
                State::Masking { left } => {
                    if *byte == FRAME_END {
                        State::Prefix { matched: 0 }
                    } else {
                        *byte = MASK;
                        if left > 1 {
                            State::Masking { left: left - 1 }
                        } else {
                            State::Prefix { matched: 0 }
                        }
                    }
                }
                State::Prefix { matched } => {
                    let matched = usize::from(matched);
                    if *byte == UPAS_PREFIX[matched] {
                        if matched + 1 == UPAS_PREFIX.len() {
                            State::Masking {
                                left: PASSWORD_LEN,
                            }
                        } else {
                            State::Prefix {
                                matched: (matched + 1) as u8,
                            }
                        }
                    } else if *byte == UPAS_PREFIX[0] {
                        // A new frame start: the prefix may begin again right here.
                        State::Prefix { matched: 1 }
                    } else {
                        State::Prefix { matched: 0 }
                    }
                }
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_exactly_the_ten_bytes_after_the_prefix() {
        let mut bytes = b"\xFDUPAS1234567890Cashier\x16\xFE".to_vec();
        Redactor::new().redact(&mut bytes);
        assert_eq!(bytes, b"\xFDUPAS**********Cashier\x16\xFE".to_vec());
    }

    #[test]
    fn upas_without_a_frame_start_is_left_alone() {
        let mut bytes = b"xUPAS1234567890".to_vec();
        Redactor::new().redact(&mut bytes);
        assert_eq!(bytes, b"xUPAS1234567890".to_vec());
    }

    #[test]
    fn a_frame_end_stops_a_short_password() {
        let mut bytes = b"\xFDUPAS12\x08\xFE\xFDDONE\x05\xFE".to_vec();
        Redactor::new().redact(&mut bytes);
        assert_eq!(bytes, b"\xFDUPAS***\xFE\xFDDONE\x05\xFE".to_vec());
    }

    #[test]
    fn a_repeated_frame_start_restarts_the_prefix() {
        let mut bytes = b"\xFD\xFDUPAS1234567890".to_vec();
        Redactor::new().redact(&mut bytes);
        assert_eq!(bytes, b"\xFD\xFDUPAS**********".to_vec());
    }
}
