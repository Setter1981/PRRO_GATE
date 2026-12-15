//! WebCheck's key-password column.
//!
//! `KEYPASS` holds the password reversibly obfuscated by WebCheck (each byte of the password in
//! the PC's ANSI code page written as three decimal digits; every digit moved up by its position
//! plus the length plus three, modulo 10; four random digits appended; the whole reversed).
//! [`webcheck_password`] undoes that; a value that is not in that form is taken as written.
//!
//! The algorithm is the one the gateway's former `webcheck_import` module carried (moved here
//! unchanged when the import left the gateway core, 2026-12-15).

use zeroize::Zeroizing;

/// Why a cashier's stored password cannot be handed to the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordProblem {
    /// WebCheck holds an EMPTY password for him (nothing, spaces, or the obfuscated form of
    /// spaces). On a register in TEST mode this is what `DB\<register>.db` may hold: WebCheck
    /// works with `DB\<register>_TS.db` then.
    Empty,
    /// It is in WebCheck's form, but a byte behind it is not a character of the code page.
    Unreadable,
}

/// The key password of a WebCheck `KEYPASS` value, as UTF-8 text (what `add-operator` gets when
/// the password is typed).
pub fn webcheck_password(stored: &str) -> Result<Zeroizing<Vec<u8>>, PasswordProblem> {
    let stored = stored.trim();
    let text: Zeroizing<String> = match deobfuscate(stored) {
        // WebCheck took the password's bytes in the PC's ANSI code page (Windows-1251 on a
        // Ukrainian Windows); ASCII is the same in it.
        Some(ansi) => Zeroizing::new(cp1251_decode(&ansi).ok_or(PasswordProblem::Unreadable)?),
        None => Zeroizing::new(stored.to_string()),
    };
    // WebCheck trims the password when it stores it and when it uses it.
    let password = text.trim();
    if password.is_empty() {
        return Err(PasswordProblem::Empty);
    }
    Ok(Zeroizing::new(password.as_bytes().to_vec()))
}

/// The bytes behind WebCheck's obfuscated form, or `None` when `s` is not in that form.
fn deobfuscate(s: &str) -> Option<Zeroizing<Vec<u8>>> {
    let digits = s.as_bytes();
    if digits.len() < 7
        || !(digits.len() - 4).is_multiple_of(3)
        || !digits.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    // The four random digits are in front once the whole is reversed: drop them, reverse back.
    let mut shifted: Zeroizing<Vec<u8>> =
        Zeroizing::new(digits[4..].iter().rev().map(|c| c - b'0').collect());
    let len = shifted.len();
    for (i, d) in shifted.iter_mut().enumerate() {
        let by = u8::try_from((len + i + 3) % 10).ok()?;
        *d = (*d + 10 - by) % 10;
    }
    // Reserved up front (more than needed), so the buffer never moves and leaves no copy.
    let mut bytes = Zeroizing::new(Vec::with_capacity(len));
    for t in shifted.chunks(3) {
        let value = u16::from(t[0]) * 100 + u16::from(t[1]) * 10 + u16::from(t[2]);
        bytes.push(u8::try_from(value).ok()?);
    }
    Some(bytes)
}

/// Windows-1251, 0x80..=0xBF (0 = a slot the code page leaves undefined: 0x98).
const CP1251_80_BF: [u16; 64] = [
    0x0402, 0x0403, 0x201A, 0x0453, 0x201E, 0x2026, 0x2020, 0x2021, // 80
    0x20AC, 0x2030, 0x0409, 0x2039, 0x040A, 0x040C, 0x040B, 0x040F, // 88
    0x0452, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, // 90
    0x0000, 0x2122, 0x0459, 0x203A, 0x045A, 0x045C, 0x045B, 0x045F, // 98
    0x00A0, 0x040E, 0x045E, 0x0408, 0x00A4, 0x0490, 0x00A6, 0x00A7, // A0
    0x0401, 0x00A9, 0x0404, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x0407, // A8
    0x00B0, 0x00B1, 0x0406, 0x0456, 0x0491, 0x00B5, 0x00B6, 0x00B7, // B0
    0x0451, 0x2116, 0x0454, 0x00BB, 0x0458, 0x0405, 0x0455, 0x0457, // B8
];

/// Windows-1251 bytes as text; `None` when a byte is a slot the code page leaves undefined.
pub fn cp1251_decode(bytes: &[u8]) -> Option<String> {
    bytes
        .iter()
        .map(|&b| match b {
            0x00..=0x7F => Some(char::from(b)),
            0x80..=0xBF => match CP1251_80_BF[usize::from(b - 0x80)] {
                0 => None,
                cp => char::from_u32(u32::from(cp)),
            },
            // А..Я, а..я
            _ => char::from_u32(0x0410 + u32::from(b - 0xC0)),
        })
        .collect()
}
