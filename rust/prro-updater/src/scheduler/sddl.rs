//! Who may change a job, read from an SDDL string (the security descriptor's text form,
//! `O:<owner>G:<group>D:<flags>(<ace>)(<ace>)…`).
//!
//! Conservative by construction: every ALLOW entry (`A`, and the object / callback allow types
//! `OA`, `XA`, `ZA`) whose trustee is neither the system account nor the administrators and
//! whose rights hold anything that allows a change counts — inherit-only entries too, the
//! condition of a callback entry is not evaluated. Deny entries never protect (they are read
//! past). A missing or NULL DACL is everybody. Any syntax this reader does not know is an
//! error, never "protected".

/// The system account and the administrators: who may change the job.
const SYSTEM: [&str; 2] = ["SY", "S-1-5-18"];
const ADMINISTRATORS: [&str; 2] = ["BA", "S-1-5-32-544"];

/// The rights that allow a change of a file (design K3a): `FILE_WRITE_DATA`, `FILE_APPEND_DATA`,
/// `FILE_WRITE_EA`, `FILE_WRITE_ATTRIBUTES`, `DELETE`, `WRITE_DAC`, `WRITE_OWNER`,
/// `GENERIC_ALL`, `GENERIC_WRITE`.
pub const WRITE_BITS: u32 =
    0x2 | 0x4 | 0x10 | 0x100 | 0x10000 | 0x40000 | 0x80000 | 0x1000_0000 | 0x4000_0000;
// Nine distinct single bits: `a | b` and `a ^ b` are the same number, so the eight `|` → `^`
// mutants of the line above are equivalent and accepted in docs/mutation/baseline/
// survivors.txt (keyed by line 19: keep the constant there). The value itself is pinned by a
// test, bit by bit.

/// What the security descriptor says about who may change the job.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Protection {
    /// The owner (`O:`), as written; `None` when the string names none (`icacls /save` writes
    /// the DACL only).
    pub owner: Option<String>,
    /// There is no DACL, or a NULL one: everybody may change it.
    pub everybody: bool,
    /// The trustees other than the system account and the administrators that hold a right
    /// allowing a change, in the order found, each once.
    pub others: Vec<String>,
}

/// Is this trustee the system account or the administrators?
pub fn is_system_or_administrators(sid: &str) -> bool {
    let sid = sid.to_ascii_uppercase();
    SYSTEM.contains(&sid.as_str()) || ADMINISTRATORS.contains(&sid.as_str())
}

/// The mask of one two-letter right of SDDL (the access-mask bits it stands for).
fn right_mask(token: &str) -> Option<u32> {
    Some(match token {
        "GA" => 0x1000_0000,
        "GR" => 0x8000_0000,
        "GW" => 0x4000_0000,
        "GX" => 0x2000_0000,
        "RC" => 0x2_0000,
        "SD" => 0x1_0000,
        "WD" => 0x4_0000,
        "WO" => 0x8_0000,
        "CC" => 0x1,
        "DC" => 0x2,
        "LC" => 0x4,
        "SW" => 0x8,
        "RP" => 0x10,
        "WP" => 0x20,
        "DT" => 0x40,
        "LO" => 0x80,
        "CR" => 0x100,
        "FA" => 0x1F_01FF,
        "FR" => 0x12_0089,
        "FW" => 0x12_0116,
        "FX" => 0x12_00A0,
        "KA" => 0xF_003F,
        "KR" => 0x2_0019,
        "KW" => 0x2_0006,
        "KX" => 0x2_0019,
        "NR" => 0x1,
        "NW" => 0x2,
        "NX" => 0x4,
        _ => return None,
    })
}

/// The access mask of an entry's rights field: a hex mask (`0x…`) or two-letter rights.
fn rights(field: &str) -> Result<u32, String> {
    if let Some(hex) = field
        .strip_prefix("0x")
        .or_else(|| field.strip_prefix("0X"))
    {
        if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!("the rights {field:?} are not a hex mask"));
        }
        return u32::from_str_radix(hex, 16).map_err(|_| format!("the rights {field:?} overflow"));
    }
    if field.is_empty() || !field.len().is_multiple_of(2) || !field.is_ascii() {
        return Err(format!("the rights {field:?} are not SDDL rights"));
    }
    let mut mask = 0;
    for at in (0..field.len()).step_by(2) {
        let token = &field[at..at + 2];
        mask |= right_mask(token).ok_or_else(|| format!("an unknown right {token:?}"))?;
    }
    Ok(mask)
}

/// A trustee: a two-letter alias or an `S-1-…` SID.
fn check_sid(sid: &str) -> Result<(), String> {
    let alias = sid.len() == 2 && sid.chars().all(|c| c.is_ascii_uppercase());
    // No byte slicing: a trustee with a non-ASCII character must be refused, not panic.
    let numeric = sid
        .strip_prefix("S-1-")
        .or_else(|| sid.strip_prefix("s-1-"))
        .is_some_and(|rest| {
            rest.split('-').all(|part| {
                !part.is_empty() && part.len() <= 10 && part.bytes().all(|b| b.is_ascii_digit())
            })
        });
    if alias || numeric {
        Ok(())
    } else {
        Err(format!("{sid:?} is not a SID"))
    }
}

/// An entry's flags: two-letter tokens of SDDL.
fn check_ace_flags(flags: &str) -> Result<(), String> {
    if !flags.len().is_multiple_of(2) || !flags.is_ascii() {
        return Err(format!("the entry flags {flags:?} are not SDDL"));
    }
    for at in (0..flags.len()).step_by(2) {
        let token = &flags[at..at + 2];
        if !["CI", "OI", "NP", "IO", "ID", "SA", "FA", "TP", "CR"].contains(&token) {
            return Err(format!("an unknown entry flag {token:?}"));
        }
    }
    Ok(())
}

/// An object entry's GUID field: empty or a GUID.
fn check_guid(guid: &str) -> Result<(), String> {
    let ok = guid.is_empty()
        || (guid.len() == 36
            && guid.char_indices().all(|(i, c)| {
                if [8, 13, 18, 23].contains(&i) {
                    c == '-'
                } else {
                    c.is_ascii_hexdigit()
                }
            }));
    if ok {
        Ok(())
    } else {
        Err(format!("{guid:?} is not a GUID"))
    }
}

/// One entry's text (inside its parentheses): `None` for a deny entry, else its trustee and
/// whether its rights allow a change.
fn ace(body: &str) -> Result<Option<(String, bool)>, String> {
    let fields: Vec<&str> = body.splitn(7, ';').collect();
    if fields.len() < 6 {
        return Err(format!("the entry ({body}) has fewer than six fields"));
    }
    let (kind, flags, rights_field, guid, inherit_guid, sid) = (
        fields[0], fields[1], fields[2], fields[3], fields[4], fields[5],
    );
    let allow = match kind {
        "A" | "OA" | "XA" | "ZA" => true,
        "D" | "OD" | "XD" => false,
        _ => return Err(format!("an entry of type {kind:?} in a DACL")),
    };
    let conditional = matches!(kind, "XA" | "XD" | "ZA");
    if fields.len() == 7 && !conditional {
        return Err(format!("the entry ({body}) has a seventh field"));
    }
    check_ace_flags(flags)?;
    let mask = rights(rights_field)?;
    check_guid(guid)?;
    check_guid(inherit_guid)?;
    check_sid(sid)?;
    if !allow {
        return Ok(None);
    }
    Ok(Some((sid.to_ascii_uppercase(), mask & WRITE_BITS != 0)))
}

/// Split an SDDL string into its components (`O`, `G`, `D`, `S`), each found at most once.
fn components(sddl: &str) -> Result<Vec<(u8, &str)>, String> {
    let b = sddl.as_bytes();
    let is_mark = |i: usize| i + 1 < b.len() && b[i + 1] == b':' && b"OGDS".contains(&b[i]);
    let mut out: Vec<(u8, &str)> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if !is_mark(i) {
            return Err(format!("not SDDL at {:?}", &sddl[i..]));
        }
        let tag = b[i];
        if out.iter().any(|(t, _)| *t == tag) {
            return Err(format!("{}: is there twice", tag as char));
        }
        i += 2;
        let start = i;
        let (mut depth, mut quoted) = (0usize, false);
        while i < b.len() {
            let c = b[i];
            if quoted {
                quoted = c != b'"';
            } else if c == b'"' {
                quoted = true;
            } else if c == b'(' {
                depth += 1;
            } else if c == b')' {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| "a ')' without its '('".to_string())?;
            } else if depth == 0 && is_mark(i) {
                break;
            }
            i += 1;
        }
        if depth != 0 || quoted {
            return Err("an entry is not closed".into());
        }
        out.push((tag, &sddl[start..i]));
    }
    Ok(out)
}

/// Read who may change the job from an SDDL string.
pub fn sddl_protection(sddl: &str) -> Result<Protection, String> {
    let sddl = sddl.trim();
    if sddl.is_empty() {
        return Err("an empty security descriptor".into());
    }
    let mut protection = Protection::default();
    let mut dacl = None;
    for (tag, value) in components(sddl)? {
        match tag {
            b'O' => {
                check_sid(value).map_err(|e| format!("the owner: {e}"))?;
                protection.owner = Some(value.to_ascii_uppercase());
            }
            b'G' => check_sid(value).map_err(|e| format!("the group: {e}"))?,
            b'D' => dacl = Some(value),
            // The audit list says nothing about who may change the job.
            _ => {}
        }
    }
    let Some(dacl) = dacl else {
        protection.everybody = true;
        return Ok(protection);
    };
    let (mut flags, mut entries) = dacl.split_at(dacl.find('(').unwrap_or(dacl.len()));
    let mut null = false;
    while !flags.is_empty() {
        if let Some(rest) = flags.strip_prefix("NO_ACCESS_CONTROL") {
            null = true;
            flags = rest;
        } else if let Some(rest) = flags
            .strip_prefix("AI")
            .or_else(|| flags.strip_prefix("AR"))
            .or_else(|| flags.strip_prefix('P'))
        {
            flags = rest;
        } else {
            return Err(format!("unknown DACL flags {flags:?}"));
        }
    }
    if null {
        if !entries.is_empty() {
            return Err("a NULL DACL with entries".into());
        }
        protection.everybody = true;
        return Ok(protection);
    }
    while !entries.is_empty() {
        let body_and_rest = entries
            .strip_prefix('(')
            .ok_or_else(|| format!("not an entry at {entries:?}"))?;
        let (mut depth, mut quoted, mut end) = (1usize, false, None);
        for (i, c) in body_and_rest.char_indices() {
            if quoted {
                quoted = c != '"';
            } else if c == '"' {
                quoted = true;
            } else if c == '(' {
                depth += 1;
            } else if c == ')' {
                depth -= 1;
                if depth == 0 {
                    end = Some(i);
                    break;
                }
            }
        }
        let end = end.ok_or_else(|| "an entry is not closed".to_string())?;
        if let Some((sid, writes)) = ace(&body_and_rest[..end])? {
            if writes && !is_system_or_administrators(&sid) && !protection.others.contains(&sid) {
                protection.others.push(sid);
            }
        }
        entries = &body_and_rest[end + 1..];
    }
    Ok(protection)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn others(sddl: &str) -> Vec<String> {
        sddl_protection(sddl).unwrap().others
    }

    #[test]
    fn system_and_administrators_only() {
        let p = sddl_protection("O:SYG:SYD:PAI(A;;FA;;;SY)(A;;FA;;;BA)").unwrap();
        assert_eq!(
            p,
            Protection {
                owner: Some("SY".into()),
                everybody: false,
                others: vec![]
            }
        );
        // Numeric SIDs, lower case, inherited entries; icacls' saved form names no owner.
        let p = sddl_protection("D:AI(A;ID;0x1f01ff;;;s-1-5-18)(A;ID;FA;;;S-1-5-32-544)").unwrap();
        assert_eq!(p.owner, None);
        assert!(!p.everybody);
        assert!(p.others.is_empty());
        // An empty DACL: nobody but the owner.
        assert_eq!(
            sddl_protection("O:BAD:").unwrap(),
            Protection {
                owner: Some("BA".into()),
                everybody: false,
                others: vec![]
            }
        );
    }

    #[test]
    fn a_read_only_entry_of_users_still_protects() {
        assert!(others("D:(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;BU)").is_empty());
        assert!(others("D:(A;;FA;;;SY)(A;;0x1200a9;;;BU)").is_empty());
        assert!(others("D:(A;;GRGX;;;AU)(A;;FX;;;WD)(A;;RC;;;BU)").is_empty());
    }

    #[test]
    fn a_write_entry_of_another_account_does_not_protect() {
        for (sddl, who) in [
            ("D:(A;;FA;;;SY)(A;;FW;;;BU)", "BU"),
            ("D:(A;;FA;;;SY)(A;;FA;;;WD)", "WD"),
            ("D:(A;;GA;;;S-1-5-21-1-2-3-1001)", "S-1-5-21-1-2-3-1001"),
            ("D:(A;;GW;;;AU)", "AU"),
            ("D:(A;;WD;;;BU)", "BU"),
            ("D:(A;;WO;;;BU)", "BU"),
            ("D:(A;;SD;;;BU)", "BU"),
            ("D:(A;;DC;;;BU)", "BU"),
            ("D:(A;;CR;;;BU)", "BU"),
            // Inherit-only still counts; so do the object and callback allow types.
            ("D:(A;OICIIO;GA;;;CO)", "CO"),
            (
                "D:(OA;;WP;;;BU)(OA;;FA;bf967aba-0de6-11d0-a285-00aa003049e2;;BU)",
                "BU",
            ),
            ("D:(XA;;FA;;;BU;(@User.x == \"a;b)\"))", "BU"),
            // A parenthesis inside a quoted string of a condition is text, not nesting.
            ("D:(XA;;FA;;;BU;(@User.x == \"a(b\"))", "BU"),
            ("D:(ZA;;FA;;;BU;(x))", "BU"),
        ] {
            assert_eq!(others(sddl), vec![who.to_string()], "{sddl}");
        }
        // Several, each once, in the order found.
        assert_eq!(
            others("D:(A;;FA;;;BU)(A;;FW;;;AU)(A;;FA;;;BU)(A;;FA;;;BA)"),
            vec!["BU".to_string(), "AU".to_string()]
        );
    }

    #[test]
    fn hex_masks_count_by_their_bits() {
        for bit in [
            0x2u32,
            0x4,
            0x10,
            0x100,
            0x10000,
            0x40000,
            0x80000,
            0x1000_0000,
            0x4000_0000,
        ] {
            let sddl = format!("D:(A;;{:#x};;;BU)", bit | 0x1);
            assert_eq!(others(&sddl), vec!["BU".to_string()], "{sddl}");
        }
        // Read, execute, synchronize, read control, list: no change.
        assert!(others("D:(A;;0x1200a9;;;BU)(A;;0X120089;;;AU)(A;;0x1;;;WD)").is_empty());
        // The design's nine bits, and nothing else.
        assert_eq!(WRITE_BITS, 0x500D_0116);
    }

    /// Every two-letter right is its access-mask bits — and allows a change exactly when one of
    /// them is a write bit (the conservative reading: a key or label right on a file counts by
    /// its bits too).
    #[test]
    fn every_right_reads_as_its_access_mask_bits() {
        for (token, mask, writes) in [
            ("GA", 0x1000_0000, true),
            ("GR", 0x8000_0000, false),
            ("GW", 0x4000_0000, true),
            ("GX", 0x2000_0000, false),
            ("RC", 0x2_0000, false),
            ("SD", 0x1_0000, true),
            ("WD", 0x4_0000, true),
            ("WO", 0x8_0000, true),
            ("CC", 0x1, false),
            ("DC", 0x2, true),
            ("LC", 0x4, true),
            ("SW", 0x8, false),
            ("RP", 0x10, true),
            ("WP", 0x20, false),
            ("DT", 0x40, false),
            ("LO", 0x80, false),
            ("CR", 0x100, true),
            ("FA", 0x1F_01FF, true),
            ("FR", 0x12_0089, false),
            ("FW", 0x12_0116, true),
            ("FX", 0x12_00A0, false),
            ("KA", 0xF_003F, true),
            ("KR", 0x2_0019, true),
            ("KW", 0x2_0006, true),
            ("KX", 0x2_0019, true),
            ("NR", 0x1, false),
            ("NW", 0x2, true),
            ("NX", 0x4, true),
        ] {
            assert_eq!(rights(token), Ok(mask), "{token}");
            let who = others(&format!("D:(A;;{token};;;BU)"));
            assert_eq!(who.is_empty(), !writes, "{token}");
        }
        // Several rights together: their bits together.
        assert_eq!(rights("CCSWLO"), Ok(0x89));
        assert_eq!(rights("GRGX"), Ok(0xA000_0000));
    }

    #[test]
    fn deny_entries_neither_protect_nor_count() {
        assert!(others("D:(D;;FA;;;BU)(A;;FA;;;SY)").is_empty());
        assert_eq!(others("D:(D;;FA;;;BU)(A;;FA;;;BU)"), vec!["BU".to_string()]);
    }

    #[test]
    fn the_owner_is_reported_as_written() {
        let p = sddl_protection("O:S-1-5-21-9-9-9-1001D:(A;;FA;;;SY)").unwrap();
        assert_eq!(p.owner.as_deref(), Some("S-1-5-21-9-9-9-1001"));
        assert!(p.others.is_empty());
        // A real account's SID: sub-authorities of up to ten digits.
        let user = "S-1-5-21-3623811015-3361044348-30300820-1013";
        let p = sddl_protection(&format!("O:{user}D:(A;;FA;;;{user})")).unwrap();
        assert_eq!(p.owner.as_deref(), Some(user));
        assert_eq!(p.others, vec![user.to_string()]);
        // Eleven digits is not a sub-authority (32 bits).
        assert!(sddl_protection("O:S-1-5-21-36238110150D:").is_err());
    }

    #[test]
    fn a_missing_or_null_dacl_is_everybody() {
        for sddl in [
            "O:SYG:SY",
            "D:NO_ACCESS_CONTROL",
            "O:BAD:PNO_ACCESS_CONTROL",
        ] {
            assert!(sddl_protection(sddl).unwrap().everybody, "{sddl}");
        }
        assert!(!sddl_protection("D:P").unwrap().everybody);
    }

    #[test]
    fn unknown_syntax_is_an_error_never_protected() {
        for sddl in [
            "",
            "garbage",
            "D:(A;;FA;;;SY",
            "D:(A;;FA;;SY)",
            "D:(Q;;FA;;;SY)",
            "D:(AU;SA;FA;;;SY)",
            "D:(A;;ZZ;;;SY)",
            "D:(A;;F;;;SY)",
            "D:(A;;;;;SY)",
            "D:(A;;0x;;;SY)",
            "D:(A;;0xG;;;SY)",
            "D:(A;;0x100000000;;;SY)",
            "D:(A;;1234;;;SY)",
            "D:(A;XX;FA;;;SY)",
            "D:(A;;FA;nope;;SY)",
            "D:(A;;FA;;;Everyone)",
            "D:(A;;FA;;;S-1-)",
            "D:(A;;FA;;;SY;(x))",
            "D:QQ(A;;FA;;;SY)",
            "D:NO_ACCESS_CONTROL(A;;FA;;;SY)",
            "D:(A;;FA;;;SY)junk",
            "D:(A;;FA;;;SY))",
            "D:(A;;FA;;;SY)D:(A;;FA;;;BU)",
            "O:S-1-5-x",
            "G:12D:",
            // An audit list that is not closed: the whole string is not read.
            "D:(A;;FA;;;SY)S:(AU;SA;FA;;;WD",
            "D:(A;;FA;;;SY)S:\"",
            // Entry flags of an odd length; a hex mask with a sign; GUIDs that are not.
            "D:(A;CIO;FA;;;SY)",
            "D:(A;;0x+2;;;BU)",
            "D:(OA;;FA;zzzzzzzz-zzzz-zzzz-zzzz-zzzzzzzzzzzz;;BU)",
            "D:(OA;;FA;abcd;;BU)",
            "D:(OA;;FA;;bf967aba-0de6-11d0-a285-00aa003049e2x;BU)",
            // Trustees: an alias is two capitals; no non-ASCII (refused, never a panic).
            "D:(A;;FA;;;EVERYONE)",
            "D:(A;;FA;;;sy)",
            "O:S-1\u{416}5D:",
            "D:(A;;FA;;;S-1-\u{416})",
        ] {
            assert!(sddl_protection(sddl).is_err(), "{sddl:?} must not read");
        }
    }

    #[test]
    fn system_and_administrators_by_alias_or_sid() {
        for sid in ["SY", "S-1-5-18", "s-1-5-18", "BA", "S-1-5-32-544"] {
            assert!(is_system_or_administrators(sid), "{sid}");
        }
        for sid in ["BU", "WD", "S-1-5-32-545", "S-1-5-180", "AU", ""] {
            assert!(!is_system_or_administrators(sid), "{sid}");
        }
    }
}
