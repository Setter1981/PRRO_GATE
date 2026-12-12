//! gzip, stored (uncompressed) deflate blocks only.
//!
//! No deflate decoder is in the workspace lockfile and the build has no network, so the
//! collector reads exactly what the gateway sends (`gzip_stored` in the gateway: stored blocks,
//! CRC-32, ISIZE) and refuses compressed blocks with a typed error (answered 415). The output is
//! capped before anything is copied, and the CRC and length are checked.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GzError {
    /// The inflated body would exceed the cap.
    TooLarge,
    /// A compressed (fixed / dynamic Huffman) deflate block.
    Unsupported,
    /// Not gzip, cut short, a bad length pair, CRC or size.
    Corrupt,
}

/// Inflate a gzip member made of stored blocks, to at most `max_out` bytes.
pub fn gunzip_stored(data: &[u8], max_out: usize) -> Result<Vec<u8>, GzError> {
    let mut r = Reader { data, pos: 0 };
    if r.take(2)? != [0x1f, 0x8b] || r.byte()? != 8 {
        return Err(GzError::Corrupt);
    }
    let flags = r.byte()?;
    r.take(6)?; // MTIME, XFL, OS
    if flags & 0x04 != 0 {
        let n = u16::from_le_bytes([r.byte()?, r.byte()?]) as usize;
        r.take(n)?;
    }
    for bit in [0x08u8, 0x10] {
        if flags & bit != 0 {
            while r.byte()? != 0 {}
        }
    }
    if flags & 0x02 != 0 {
        r.take(2)?;
    }
    let mut out = Vec::new();
    loop {
        let header = r.byte()?;
        if (header >> 1) & 0b11 != 0 {
            return Err(GzError::Unsupported);
        }
        let len = u16::from_le_bytes([r.byte()?, r.byte()?]);
        let nlen = u16::from_le_bytes([r.byte()?, r.byte()?]);
        if len != !nlen {
            return Err(GzError::Corrupt);
        }
        if out.len() + usize::from(len) > max_out {
            return Err(GzError::TooLarge);
        }
        out.extend_from_slice(r.take(usize::from(len))?);
        if header & 1 == 1 {
            break;
        }
    }
    let crc = u32::from_le_bytes(r.take(4)?.try_into().map_err(|_| GzError::Corrupt)?);
    let size = u32::from_le_bytes(r.take(4)?.try_into().map_err(|_| GzError::Corrupt)?);
    if crc != crc32(&out) || size != out.len() as u32 || r.pos != data.len() {
        return Err(GzError::Corrupt);
    }
    Ok(out)
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], GzError> {
        let end = self.pos.checked_add(n).ok_or(GzError::Corrupt)?;
        let s = self.data.get(self.pos..end).ok_or(GzError::Corrupt)?;
        self.pos = end;
        Ok(s)
    }
    fn byte(&mut self) -> Result<u8, GzError> {
        Ok(self.take(1)?[0])
    }
}

/// The gateway's encoder (stored blocks) — for tests and tools.
pub fn gzip_stored(data: &[u8]) -> Vec<u8> {
    const MAX_STORED: usize = 0xFFFF;
    let mut out = Vec::with_capacity(data.len() + 5 * (data.len() / MAX_STORED + 1) + 18);
    out.extend_from_slice(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff]);
    let mut blocks = data.chunks(MAX_STORED).peekable();
    if blocks.peek().is_none() {
        out.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    }
    while let Some(block) = blocks.next() {
        out.push(u8::from(blocks.peek().is_none()));
        let len = block.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(block);
    }
    out.extend_from_slice(&crc32(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 == 1 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = crc_table();

/// CRC-32 (IEEE), gzip's checksum.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = CRC_TABLE[((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_refuses() {
        for n in [0usize, 1, 70_000, 200_000] {
            let data: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
            assert_eq!(gunzip_stored(&gzip_stored(&data), n).unwrap(), data);
        }
        let big = gzip_stored(&[7u8; 1000]);
        assert_eq!(gunzip_stored(&big, 999), Err(GzError::TooLarge));
        let mut bad = gzip_stored(b"hello");
        let last = bad.len() - 5;
        bad[last] ^= 1;
        assert_eq!(gunzip_stored(&bad, 100), Err(GzError::Corrupt));
        // A fixed-Huffman block (BTYPE = 01).
        let mut fixed = gzip_stored(b"hello");
        fixed[10] = 0b011;
        assert_eq!(gunzip_stored(&fixed, 100), Err(GzError::Unsupported));
        assert_eq!(gunzip_stored(b"{}", 100), Err(GzError::Corrupt));
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
