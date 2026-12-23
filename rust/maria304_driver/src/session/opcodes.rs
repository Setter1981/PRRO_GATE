//! Every command name the vendor's client library can send (and the few more
//! this crate has met), in one table: name → class, and the code of a refusal
//! where the gateway has nothing to turn the command into.
//!
//! This is the only place that says what a command name is. The translator
//! ([`super::canonical`]) and the mirror's splitter
//! (`windows/maria304-mirror/src/ops.rs`) ask it; neither keeps a list of its
//! own. What each name becomes, in words: the table in
//! `windows/maria304-mirror/README.md` (a test there keeps the two in step).
//!
//! A name is the first four characters of a frame, letter case included:
//! `COMP` and `comp`, `NREP` and `nrep` are different commands.

/// What a command is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// `PREP`: opens a sale or return receipt.
    ReceiptOpen,
    /// `BCHN`: names the receipt a return refers to, before its `PREP`.
    ReturnReference,
    /// A sale or return line.
    Line,
    /// Says something of the next line.
    LineAttribute,
    /// Changes the receipt's total: a discount, a certificate, bonuses, a
    /// club card, an advance.
    Adjustment,
    /// Says something of a payment, or is one (`CSHG`).
    PaymentDetail,
    /// `COMP` / `comp`.
    Close,
    /// `CANC`.
    Cancel,
    /// Opens or closes the shift, or moves service cash.
    ServiceOperation,
    /// A shift or period report of the fiscal memory.
    Report,
    /// A receipt for an advance, or for its refund.
    AdvanceReceipt,
    /// A money-transfer receipt.
    TransferReceipt,
    /// Printing, the display, the drawer, the cutter: nothing fiscal, also
    /// inside a receipt.
    NonFiscal,
    /// A query, the keep-alive, settlement.
    Read,
    /// The login and the virtual key.
    Session,
    /// A setting of the device.
    Setup,
}

/// Names of one class that share a refusal, or have none.
#[derive(Debug, Clone, Copy)]
pub struct Group {
    /// What they are for.
    pub class: Class,
    /// The code they are refused with, when the gateway has no command, or no
    /// document, for them.
    pub refused: Option<&'static str>,
    /// The names.
    pub names: &'static [&'static str],
}

const fn group(class: Class, names: &'static [&'static str]) -> Group {
    Group {
        class,
        refused: None,
        names,
    }
}

const fn refused(class: Class, code: &'static str, names: &'static [&'static str]) -> Group {
    Group {
        class,
        refused: Some(code),
        names,
    }
}

/// The table. Every name stands in it once.
pub const TABLE: &[Group] = &[
    // A sale or return receipt.
    group(Class::ReceiptOpen, &["PREP"]),
    group(Class::ReturnReference, &["BCHN"]),
    group(Class::Line, &["FICD", "BFCD", "FISC", "BFIS"]),
    // The goods are in the device's memory, not in the frame.
    refused(
        Class::Line,
        "PROGRAMMED_ARTICLE_NOT_SUPPORTED",
        &["ARFI", "ARBF"],
    ),
    group(Class::LineAttribute, &["NLPR", "ACLD", "FINF", "TGCD"]),
    group(
        Class::Adjustment,
        &[
            "mDIS", "SERT", "mSRT", "BONS", "mBNS", "CLCR", "mCLC", "AVNS", "mAVN", "BAAR", "BAAV",
        ],
    ),
    // `CVAL`: nothing is known of it but its name.
    group(Class::PaymentDetail, &["PSDt", "CSHG", "FOPL", "CVAL"]),
    group(Class::Close, &["COMP", "comp"]),
    group(Class::Cancel, &["CANC"]),
    // The shift, service cash, reports of the fiscal memory.
    group(Class::ServiceOperation, &["nrep", "NULL", "NREP", "CAIO"]),
    group(Class::Report, &["ZREP"]),
    // The gateway's periodic report takes neither dates nor Z numbers, and
    // its ingress refuses it.
    refused(
        Class::Report,
        "PERIOD_REPORT",
        &["FIRN", "IREN", "FIRP", "IREP"],
    ),
    // Receipts the gateway has no document for. `AVNS` stands inside an
    // advance receipt too, with the layout it has as an adjustment.
    refused(
        Class::AdvanceReceipt,
        "ADVANCE_RECEIPT_NOT_SUPPORTED",
        &["PRAV", "AVLS", "CAVL", "PRBA"],
    ),
    refused(
        Class::TransferReceipt,
        "TRANSFER_RECEIPT_NOT_SUPPORTED",
        &["PPRE", "PSPR", "PRPR", "PSUM"],
    ),
    // Goods groups, free text, barcodes and pictures; documents of text; the
    // last receipt again; the article, discount and payment-id reports.
    group(
        Class::NonFiscal,
        &[
            "GRBG", "GREN", "TEXT", "CTXT", "PCOD", "GCPR", "GCSZ", "GCLN", "DBEG", "PRTX", "SLPB",
            "COPY", "ARTZ", "DIZV", "PFOP",
        ],
    ),
    // The drawer, the cutter, the paper, the beeper, the display.
    group(
        Class::NonFiscal,
        &["KASS", "CUTR", "FEED", "BEEP", "DISP", "DISp", "DIsp"],
    ),
    // The coupon printer.
    group(
        Class::NonFiscal,
        &[
            "CPNX", "CPCL", "CPPR", "PRBF", "PRFN", "CLBF", "CLFN", "FNST", "BFST",
        ],
    ),
    group(
        Class::Read,
        &[
            "CONF", "CONf", "GETD", "GLCN", "ZSTA", "CCAS", "CFIS", "CFOP", "CNAL", "ARTD", "XMLS",
            "XMLX", "SYNC", "MDMD", "SPKF", "TSES",
        ],
    ),
    group(Class::Session, &["CSIN", "UPAS", "SVSL"]),
    // Cash rounding: the gateway has no such setting. A bare `PZKR` is a
    // query ([`ignored`]).
    refused(Class::Setup, "CASH_ROUNDING", &["SZKR", "PZKR"]),
    refused(Class::Setup, "DEVICE_TAX_PROGRAMMING", &["NALG", "NNAM"]),
    group(
        Class::Setup,
        &[
            "HEAD", "BOTM", "BOTm", "LUPC", "AUPC", "CHQR", "TMOD", "NCDC", "STFL", "PPOD", "TABL",
            "DEPT", "NPDI", "ZDNM", "ARMO", "prds", "pset", "SPAS", "CTIM", "BLFI", "DSTR",
        ],
    ),
];

/// The name of a frame's command: its first four characters.
#[must_use]
pub fn name_of(text: &str) -> &str {
    text.char_indices()
        .nth(4)
        .map_or(text, |(end, _)| &text[..end])
}

/// The row of `name`; `None` for a name this crate does not know.
#[must_use]
pub fn find(name: &str) -> Option<&'static Group> {
    TABLE.iter().find(|group| group.names.contains(&name))
}

/// Whether the command `text` (name and parameters) has no fiscal meaning: it
/// is never mirrored, nothing is lost by that, and inside a receipt it is no
/// part of the receipt.
#[must_use]
pub fn ignored(text: &str) -> bool {
    if text == "PZKR" {
        return true;
    }
    find(name_of(text)).is_some_and(|group| {
        group.refused.is_none()
            && matches!(
                group.class,
                Class::NonFiscal | Class::Read | Class::Session | Class::Setup
            )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn every_name_is_four_characters_and_stands_in_the_table_once() {
        let mut seen = BTreeSet::new();
        for name in TABLE.iter().flat_map(|group| group.names) {
            assert_eq!(name.chars().count(), 4, "{name}");
            assert!(seen.insert(name), "{name} stands twice");
        }
    }

    #[test]
    fn a_name_is_cut_by_characters_and_its_letter_case_counts() {
        assert_eq!(name_of("COMP0000"), "COMP");
        assert_eq!(name_of("ЇЖАК123"), "ЇЖАК");
        assert_eq!(name_of("AB"), "AB");
        assert_eq!(find("Prep").map(|group| group.class), None);
        assert_eq!(find("comp").map(|group| group.class), Some(Class::Close));
    }

    #[test]
    fn a_bare_pzkr_asks_and_one_with_a_number_sets() {
        assert!(ignored("PZKR"));
        assert!(!ignored("PZKR050"));
        assert!(!ignored("SZKR1"));
        assert!(!ignored("NALG0"));
        assert!(!ignored("XYZW"));
    }
}
