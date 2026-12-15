//! A streaming gzip (RFC 1952) / DEFLATE (RFC 1951) DECODER for the archive exchange file.
//!
//! The workspace has no inflate implementation and the project adds no crate for one: this is
//! a small, read-only, fail-closed decoder in the shape of zlib's reference `puff` (canonical
//! Huffman codes decoded bit by bit, the 32 KiB window kept in the output buffer). It streams —
//! an archive file can be gigabytes — and never panics on any input: every malformed stream is
//! an `InvalidData` error, a stream cut short an `UnexpectedEof`.
//!
//! Checked: the gzip magic, method 8, the reserved flag bits, each member's CRC-32 and size;
//! every block type, code table and back-reference (a distance never reaches before the
//! member's own output). Several members one after another are read as one stream (RFC 1952
//! §2.2); anything else after the last member is refused.

use std::io::{self, Read};

const MAX_BITS: usize = 15;
const MAX_LIT_CODES: usize = 286;
const MAX_DIST_CODES: usize = 30;
const FIXED_LIT_CODES: usize = 288;
const WINDOW: usize = 32 * 1024;
/// How much output one decoding step makes at most before it is handed out.
const STEP_OUTPUT: usize = 16 * 1024;

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
/// The order the code-length code lengths come in.
const CODE_LENGTH_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("gzip: {what}"))
}

fn eof() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "gzip: the stream ends too early",
    )
}

// ─── CRC-32 (IEEE 802.3, reflected, polynomial 0xEDB88320) ───────────────────────────────

const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut n = 0;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[n] = c;
        n += 1;
    }
    table
};

fn crc32_update(crc: u32, bytes: &[u8]) -> u32 {
    let mut c = !crc;
    for b in bytes {
        c = CRC_TABLE[((c ^ u32::from(*b)) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

// ─── Bits ────────────────────────────────────────────────────────────────────────────────

/// The input, read a buffer at a time, handed out in bits (least significant first) or in
/// whole bytes once aligned.
struct Bits<R: Read> {
    input: R,
    buf: Box<[u8]>,
    pos: usize,
    len: usize,
    bit_buf: u32,
    bit_count: u32,
}

impl<R: Read> Bits<R> {
    fn new(input: R) -> Self {
        Bits {
            input,
            buf: vec![0u8; 64 * 1024].into_boxed_slice(),
            pos: 0,
            len: 0,
            bit_buf: 0,
            bit_count: 0,
        }
    }

    /// The next byte, or `None` at the end of the input.
    fn try_byte(&mut self) -> io::Result<Option<u8>> {
        if self.pos == self.len {
            self.len = loop {
                match self.input.read(&mut self.buf) {
                    Ok(n) => break n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            };
            self.pos = 0;
            if self.len == 0 {
                return Ok(None);
            }
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        Ok(Some(b))
    }

    fn byte(&mut self) -> io::Result<u8> {
        self.try_byte()?.ok_or_else(eof)
    }

    /// `need` (0..=16) bits.
    fn bits(&mut self, need: u32) -> io::Result<u32> {
        while self.bit_count < need {
            self.bit_buf |= u32::from(self.byte()?) << self.bit_count;
            self.bit_count += 8;
        }
        let value = self.bit_buf & ((1u32 << need) - 1);
        self.bit_buf >>= need;
        self.bit_count -= need;
        Ok(value)
    }

    /// Drop the bits left of the current byte.
    fn align(&mut self) {
        self.bit_buf = 0;
        self.bit_count = 0;
    }

    fn u16_le(&mut self) -> io::Result<u16> {
        Ok(u16::from(self.byte()?) | (u16::from(self.byte()?) << 8))
    }

    fn u32_le(&mut self) -> io::Result<u32> {
        Ok(u32::from(self.u16_le()?) | (u32::from(self.u16_le()?) << 16))
    }

    /// Append `n` aligned bytes to `out`.
    fn copy_bytes(&mut self, mut n: usize, out: &mut Vec<u8>) -> io::Result<()> {
        while n > 0 {
            if self.pos == self.len {
                let b = self.byte()?;
                out.push(b);
                n -= 1;
                continue;
            }
            let take = n.min(self.len - self.pos);
            out.extend_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            n -= take;
        }
        Ok(())
    }
}

// ─── Huffman codes ───────────────────────────────────────────────────────────────────────

/// A canonical Huffman code: how many codes of each length, and the symbols in code order.
struct Huffman {
    count: [u16; MAX_BITS + 1],
    symbol: Vec<u16>,
}

impl Huffman {
    /// Build the code from each symbol's code length. `Err` — over-subscribed; `Ok((code,
    /// left))` — `left` is 0 for a complete code, more for an incomplete one.
    fn new(lengths: &[u8]) -> io::Result<(Huffman, i32)> {
        let mut count = [0u16; MAX_BITS + 1];
        for &len in lengths {
            count[usize::from(len)] += 1;
        }
        if usize::from(count[0]) == lengths.len() {
            // No codes at all: complete, and any decode fails.
            return Ok((
                Huffman {
                    count,
                    symbol: Vec::new(),
                },
                0,
            ));
        }
        let mut left: i32 = 1;
        for &c in &count[1..] {
            left <<= 1;
            left -= i32::from(c);
            if left < 0 {
                return Err(invalid("an over-subscribed code"));
            }
        }
        let mut offsets = [0u16; MAX_BITS + 1];
        for len in 1..MAX_BITS {
            offsets[len + 1] = offsets[len] + count[len];
        }
        let mut symbol = vec![0u16; lengths.len()];
        for (sym, &len) in lengths.iter().enumerate() {
            if len != 0 {
                let slot = &mut offsets[usize::from(len)];
                symbol[usize::from(*slot)] = sym as u16;
                *slot += 1;
            }
        }
        Ok((Huffman { count, symbol }, left))
    }

    /// The code for `lengths`, which may be incomplete only when it is a single code of one
    /// bit (RFC 1951 allows one distance code; zlib also writes one literal code so).
    fn new_allow_single(lengths: &[u8]) -> io::Result<Huffman> {
        let (code, left) = Huffman::new(lengths)?;
        let used = lengths.len() - usize::from(code.count[0]);
        if left > 0 && used != usize::from(code.count[1]) {
            return Err(invalid("an incomplete code"));
        }
        Ok(code)
    }
}

impl<R: Read> Bits<R> {
    fn decode(&mut self, code: &Huffman) -> io::Result<u16> {
        let (mut value, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..=MAX_BITS {
            value |= self.bits(1)? as i32;
            let count = i32::from(code.count[len]);
            if value - count < first {
                return code
                    .symbol
                    .get((index + (value - first)) as usize)
                    .copied()
                    .ok_or_else(|| invalid("a code without a symbol"));
            }
            index += count;
            first += count;
            first <<= 1;
            value <<= 1;
        }
        Err(invalid("a code that is not in the table"))
    }
}

// ─── The reader ──────────────────────────────────────────────────────────────────────────

enum State {
    /// Before the first member's header.
    Start,
    /// Before a block header (or the member's end when the last block is done).
    BlockHeader,
    /// Inside a stored block: bytes still to copy.
    Stored(usize),
    /// Inside a compressed block.
    Codes(Box<(Huffman, Huffman)>),
    /// The member's last block is done: its CRC and size follow.
    MemberEnd,
    Done,
}

/// The decompressed bytes of a gzip stream, as a [`Read`].
pub struct GzipReader<R: Read> {
    bits: Bits<R>,
    state: State,
    last_block: bool,
    /// The window (at most [`WINDOW`] bytes already handed out) and the output not yet
    /// handed out, from `unread` on.
    out: Vec<u8>,
    unread: usize,
    /// The current member's CRC-32, size (mod 2^32) and bytes made so far.
    crc: u32,
    size: u32,
    member_output: u64,
}

impl<R: Read> GzipReader<R> {
    pub fn new(input: R) -> Self {
        GzipReader {
            bits: Bits::new(input),
            state: State::Start,
            last_block: false,
            out: Vec::with_capacity(4 * WINDOW),
            unread: 0,
            crc: 0,
            size: 0,
            member_output: 0,
        }
    }

    /// The input, once the stream has been read to its end.
    pub fn into_inner(self) -> R {
        self.bits.input
    }

    /// A member's header, its first byte already read when `first` is `Some`.
    fn member_header(&mut self, first: Option<u8>) -> io::Result<()> {
        let id1 = match first {
            Some(b) => b,
            None => self.bits.byte()?,
        };
        let id2 = self.bits.byte()?;
        if (id1, id2) != (0x1f, 0x8b) {
            return Err(invalid("not a gzip stream"));
        }
        if self.bits.byte()? != 8 {
            return Err(invalid("a compression method other than deflate"));
        }
        let flags = self.bits.byte()?;
        if flags & 0xe0 != 0 {
            return Err(invalid("reserved header flags are set"));
        }
        for _ in 0..6 {
            self.bits.byte()?; // modification time, extra flags, operating system
        }
        if flags & 0x04 != 0 {
            let extra = self.bits.u16_le()?;
            for _ in 0..extra {
                self.bits.byte()?;
            }
        }
        for flag in [0x08u8, 0x10] {
            // A file name, a comment: zero-terminated.
            if flags & flag != 0 {
                while self.bits.byte()? != 0 {}
            }
        }
        if flags & 0x02 != 0 {
            self.bits.u16_le()?; // the header's own CRC-16
        }
        self.crc = 0;
        self.size = 0;
        self.member_output = 0;
        self.last_block = false;
        Ok(())
    }

    /// A block's header; the next state.
    fn block_header(&mut self) -> io::Result<State> {
        if self.last_block {
            return Ok(State::MemberEnd);
        }
        self.last_block = self.bits.bits(1)? == 1;
        match self.bits.bits(2)? {
            0 => {
                self.bits.align();
                let len = self.bits.u16_le()?;
                let nlen = self.bits.u16_le()?;
                if len != !nlen {
                    return Err(invalid("a stored block's length does not match its check"));
                }
                Ok(State::Stored(usize::from(len)))
            }
            1 => {
                let mut lengths = [0u8; FIXED_LIT_CODES];
                for (sym, len) in lengths.iter_mut().enumerate() {
                    *len = match sym {
                        0..=143 => 8,
                        144..=255 => 9,
                        256..=279 => 7,
                        _ => 8,
                    };
                }
                let (lit, _) = Huffman::new(&lengths)?;
                let (dist, _) = Huffman::new(&[5u8; MAX_DIST_CODES])?;
                Ok(State::Codes(Box::new((lit, dist))))
            }
            2 => self.dynamic_tables(),
            _ => Err(invalid("a block of the reserved type 3")),
        }
    }

    fn dynamic_tables(&mut self) -> io::Result<State> {
        let nlen = self.bits.bits(5)? as usize + 257;
        let ndist = self.bits.bits(5)? as usize + 1;
        let ncode = self.bits.bits(4)? as usize + 4;
        if nlen > MAX_LIT_CODES || ndist > MAX_DIST_CODES {
            return Err(invalid("too many length or distance codes"));
        }
        let mut code_lengths = [0u8; 19];
        for &slot in &CODE_LENGTH_ORDER[..ncode] {
            code_lengths[slot] = self.bits.bits(3)? as u8;
        }
        let (length_code, left) = Huffman::new(&code_lengths)?;
        if left != 0 {
            return Err(invalid("an incomplete code-length code"));
        }
        let mut lengths = [0u8; MAX_LIT_CODES + MAX_DIST_CODES];
        let mut index = 0;
        while index < nlen + ndist {
            let symbol = self.bits.decode(&length_code)?;
            if symbol < 16 {
                lengths[index] = symbol as u8;
                index += 1;
                continue;
            }
            let (value, repeat) = match symbol {
                16 => {
                    if index == 0 {
                        return Err(invalid("a repeat with no length before it"));
                    }
                    (lengths[index - 1], 3 + self.bits.bits(2)? as usize)
                }
                17 => (0, 3 + self.bits.bits(3)? as usize),
                _ => (0, 11 + self.bits.bits(7)? as usize),
            };
            if index + repeat > nlen + ndist {
                return Err(invalid("code lengths run past their count"));
            }
            lengths[index..index + repeat].fill(value);
            index += repeat;
        }
        if lengths[256] == 0 {
            return Err(invalid("no end-of-block code"));
        }
        let lit = Huffman::new_allow_single(&lengths[..nlen])?;
        let dist = Huffman::new_allow_single(&lengths[nlen..nlen + ndist])?;
        Ok(State::Codes(Box::new((lit, dist))))
    }

    /// Decode symbols of a compressed block until [`STEP_OUTPUT`] bytes are made or the
    /// block ends. `true` — the block ended.
    fn codes(&mut self, tables: &(Huffman, Huffman)) -> io::Result<bool> {
        let (lit, dist) = tables;
        let start = self.out.len();
        while self.out.len() - start < STEP_OUTPUT {
            let symbol = self.bits.decode(lit)?;
            if symbol < 256 {
                self.out.push(symbol as u8);
                continue;
            }
            if symbol == 256 {
                return Ok(true);
            }
            let i = usize::from(symbol - 257);
            if i >= LENGTH_BASE.len() {
                return Err(invalid("an invalid length code"));
            }
            let length =
                usize::from(LENGTH_BASE[i]) + self.bits.bits(u32::from(LENGTH_EXTRA[i]))? as usize;
            let d = usize::from(self.bits.decode(dist)?);
            if d >= DIST_BASE.len() {
                return Err(invalid("an invalid distance code"));
            }
            let distance =
                usize::from(DIST_BASE[d]) + self.bits.bits(u32::from(DIST_EXTRA[d]))? as usize;
            let made_in_member = self.member_output + (self.out.len() - start) as u64;
            if distance > self.out.len() || distance as u64 > made_in_member {
                return Err(invalid("a distance too far back"));
            }
            for _ in 0..length {
                let b = self.out[self.out.len() - distance];
                self.out.push(b);
            }
        }
        Ok(false)
    }

    /// The member's CRC and size; then the next member or the end.
    fn member_end(&mut self) -> io::Result<State> {
        self.bits.align();
        let crc = self.bits.u32_le()?;
        let size = self.bits.u32_le()?;
        if crc != self.crc {
            return Err(invalid("the CRC-32 does not match"));
        }
        if size != self.size {
            return Err(invalid("the size does not match"));
        }
        match self.bits.try_byte()? {
            None => Ok(State::Done),
            Some(0x1f) => {
                self.member_header(Some(0x1f))?;
                Ok(State::BlockHeader)
            }
            Some(_) => Err(invalid("bytes after the gzip stream")),
        }
    }

    /// One step: some output, or a move to the next state.
    fn step(&mut self) -> io::Result<()> {
        // The window keeps at most WINDOW bytes already handed out.
        if self.unread == self.out.len() && self.out.len() > 2 * WINDOW {
            self.out.drain(..self.out.len() - WINDOW);
            self.unread = self.out.len();
        }
        let start = self.out.len();
        let state = std::mem::replace(&mut self.state, State::Done);
        self.state = match state {
            State::Start => {
                self.member_header(None)?;
                State::BlockHeader
            }
            State::BlockHeader => self.block_header()?,
            State::Stored(remaining) => {
                if remaining == 0 {
                    State::BlockHeader
                } else {
                    let n = remaining.min(STEP_OUTPUT);
                    self.bits.copy_bytes(n, &mut self.out)?;
                    State::Stored(remaining - n)
                }
            }
            State::Codes(tables) => {
                if self.codes(&tables)? {
                    State::BlockHeader
                } else {
                    State::Codes(tables)
                }
            }
            State::MemberEnd => self.member_end()?,
            State::Done => State::Done,
        };
        let made = &self.out[start..];
        self.crc = crc32_update(self.crc, made);
        self.size = self.size.wrapping_add(made.len() as u32);
        self.member_output += made.len() as u64;
        Ok(())
    }
}

impl<R: Read> Read for GzipReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.unread < self.out.len() {
                let n = buf.len().min(self.out.len() - self.unread);
                buf[..n].copy_from_slice(&self.out[self.unread..self.unread + n]);
                self.unread += n;
                return Ok(n);
            }
            if matches!(self.state, State::Done) {
                return Ok(0);
            }
            // A failed step leaves the reader done: no output after an error.
            if let Err(e) = self.step() {
                self.state = State::Done;
                self.unread = self.out.len();
                return Err(e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// zlib's output for "hello hello hello archive\n" (level 9: one fixed-code block).
    const FIXED: &str = "1f8b08000000000002ffcb48cdc9c957c84022138b923332cb52b900de07859b1a000000";

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn inflate(bytes: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        GzipReader::new(bytes).read_to_end(&mut out)?;
        Ok(out)
    }

    /// What `tests/fixtures/archive/inflate_blocks.gz` holds (zlib level 9 in three flushes:
    /// dynamic-code blocks, an empty stored block, back-references up to ~28 KiB, a short
    /// last part).
    fn blocks_plain() -> Vec<u8> {
        let part1: Vec<u8> = (0..600u32)
            .flat_map(|i| format!("{i:05} archive line {}\n", (i * 31) % 13).into_bytes())
            .collect();
        let mut all = part1.clone();
        all.extend("abc".repeat(5000).into_bytes());
        all.extend_from_slice(&part1[..5000]);
        all.extend("the end\n".repeat(10).into_bytes());
        all
    }

    const BLOCKS: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/archive/inflate_blocks.gz"
    ));

    #[test]
    fn fixed_code_block() {
        assert_eq!(
            inflate(&hex(FIXED)).unwrap(),
            b"hello hello hello archive\n"
        );
    }

    #[test]
    fn dynamic_blocks_stored_block_and_long_distances() {
        assert_eq!(inflate(BLOCKS).unwrap(), blocks_plain());
    }

    #[test]
    fn stored_blocks_of_any_size() {
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let gz = crate::transports::dps_cmd::http::gzip_stored(&data);
        assert_eq!(inflate(&gz).unwrap(), data);
        assert_eq!(
            inflate(&crate::transports::dps_cmd::http::gzip_stored(b"")).unwrap(),
            b""
        );
    }

    #[test]
    fn members_one_after_another() {
        let mut two = hex(FIXED);
        two.extend_from_slice(BLOCKS);
        let mut expected = b"hello hello hello archive\n".to_vec();
        expected.extend(blocks_plain());
        assert_eq!(inflate(&two).unwrap(), expected);
    }

    #[test]
    fn every_cut_short_stream_is_an_error() {
        for bytes in [hex(FIXED), BLOCKS.to_vec()] {
            for cut in 0..bytes.len() {
                let e = inflate(&bytes[..cut]).expect_err("a stream cut short");
                assert!(
                    matches!(
                        e.kind(),
                        io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData
                    ),
                    "cut at {cut}: {e}"
                );
            }
        }
        // Cut before the CRC: the decoder must say "too early", not "damaged".
        let fixed = hex(FIXED);
        let e = inflate(&fixed[..fixed.len() - 8]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn crc_size_magic_and_trailing_bytes_are_checked() {
        let fixed = hex(FIXED);
        let n = fixed.len();
        let mut bad_crc = fixed.clone();
        bad_crc[n - 8] ^= 1;
        assert_eq!(
            inflate(&bad_crc).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let mut bad_size = fixed.clone();
        bad_size[n - 1] ^= 1;
        assert_eq!(
            inflate(&bad_size).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let mut bad_magic = fixed.clone();
        bad_magic[1] = 0x8c;
        assert_eq!(
            inflate(&bad_magic).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let mut trailing = fixed.clone();
        trailing.push(0);
        assert_eq!(
            inflate(&trailing).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        // Block type 3: the first block header's type bits set to 11.
        let mut reserved = fixed;
        reserved[10] |= 0b110;
        assert_eq!(
            inflate(&reserved).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn damaged_streams_never_panic() {
        for (i, original) in [hex(FIXED), BLOCKS.to_vec()].into_iter().enumerate() {
            let stride = if original.len() > 100 { 7 } else { 1 };
            for pos in (10..original.len()).step_by(stride) {
                for bit in [0x01u8, 0x10, 0x80] {
                    let mut damaged = original.clone();
                    damaged[pos] ^= bit;
                    // Any outcome but a panic; a damaged stream that still decodes is caught
                    // by the CRC unless the flip hit unused padding bits.
                    let _ = inflate(&damaged);
                }
            }
            assert!(inflate(&original).is_ok(), "vector {i}");
        }
    }

    #[test]
    fn crc32_known_value() {
        assert_eq!(crc32_update(0, b"123456789"), 0xCBF4_3926);
    }
}
