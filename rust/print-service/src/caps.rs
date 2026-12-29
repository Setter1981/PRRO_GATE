//! A printer's capabilities: a common base (58 mm / 80 mm) plus a short list of differences.
//!
//! The order a printer's capabilities are built in is: the base's defaults, then the printer's
//! own differences ([`Overrides`]). A named preset (a model's known differences, kept apart from
//! the printer's entry) will go between the two in a later version; it will be one more
//! [`Overrides`] applied by [`Capabilities::build`] — there is no preset format yet.

use crate::codepage::CodePage;
use crate::drawn::{Mono, Which};
use crate::picture::Way;
use print_contract::v2::{Barcode, Beep, DensityCommand, Images, StoredLogo, TEXT_SCALES};
use print_contract::{Base, Cut, Qr};

/// Characters per line accepted in settings and inline printers.
pub const CHARS_PER_LINE: std::ops::RangeInclusive<u16> = 16..=128;

/// Dots across the paper accepted in a described printer's profile, its `print_area_dots` too.
pub const DOTS_PER_LINE: std::ops::RangeInclusive<u16> = 200..=1200;

/// What a printer can do, as the service lays jobs out for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    pub base: Base,
    pub chars_per_line: u16,
    pub code_page: CodePage,
    pub code_page_number: u8,
    pub cut: Cut,
    pub qr: Qr,
    /// The QR module size (dots) when the item gives none.
    pub qr_size: u8,
    pub drawer: bool,
    // What only a version 2 profile can change.
    /// How the service sends a QR code it draws; `None`: the printer (or its Windows driver) draws
    /// it, or there is none.
    pub picture: Option<Way>,
    pub barcode: Barcode,
    pub dots_per_line: u16,
    /// The width of the paper a job tells the printer, in dots; `None`: it does not.
    pub print_area_dots: Option<u16>,
    /// Characters to the line in the printer's small font.
    pub chars_per_line_condensed: u16,
    pub beep: Beep,
    /// Sent at the beginning of each job.
    pub density: Option<(DensityCommand, i16)>,
    /// The most times its letters are enlarged for a `text` with a `width` or a `height`.
    pub max_text_scale: u8,
    pub image: Images,
    pub stored_logo: StoredLogo,
    /// The lines of text the service draws, and what with.
    pub drawn: Which,
    pub mono: Mono,
}

/// Differences from a base, as the settings (or an inline printer) give them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overrides {
    pub chars_per_line: Option<u16>,
    pub code_page: Option<String>,
    pub code_page_number: Option<u8>,
    pub cut: Option<Cut>,
    pub qr: Option<Qr>,
    pub drawer: Option<bool>,
}

impl Capabilities {
    /// The base's defaults.
    ///
    /// * 58 mm: 32 characters (a 384-dot head, 12-dot font), no cutter, QR module 5.
    /// * 80 mm: 48 characters (a 576-dot head), partial cut, QR module 6.
    /// * Both: `cp866` as number 17 (Epson's `PC866`, the Cyrillic page printers most often
    ///   have) — it has **no** Ukrainian `і`/`ґ`: for Ukrainian text set `code_page = "cp1251"`
    ///   (or `cp1125`) and the number from the printer's self-test page; QR native; no drawer.
    /// * The small font: 42 characters on 58 mm, 64 on 80 mm (a 9-dot font).
    pub fn base_defaults(base: Base) -> Capabilities {
        let (chars_per_line, cut, qr_size) = match base {
            Base::Mm58 => (32, Cut::None, 5),
            Base::Mm80 => (48, Cut::Partial, 6),
        };
        let (dots_per_line, chars_per_line_condensed) = match base {
            Base::Mm58 => (384, 42),
            Base::Mm80 => (576, 64),
        };
        Capabilities {
            base,
            chars_per_line,
            code_page: CodePage::Cp866,
            code_page_number: CodePage::Cp866.default_number(),
            cut,
            qr: Qr::Native,
            qr_size,
            drawer: false,
            picture: None,
            barcode: Barcode::Native,
            dots_per_line,
            // Version 1's bytes stay as they are; version 2's default is in `described`.
            print_area_dots: None,
            chars_per_line_condensed,
            beep: Beep::None,
            density: None,
            max_text_scale: *TEXT_SCALES.end(),
            image: Images::Picture,
            stored_logo: StoredLogo::None,
            drawn: Which::None,
            mono: Mono::default(),
        }
    }

    /// Whether the service draws this line of text.
    pub fn draws(&self, line: &str) -> bool {
        let lacks = |c| self.code_page.encode(c).is_none();
        match self.drawn {
            Which::None => false,
            Which::Lacking => line.chars().any(lacks),
            Which::All => true,
        }
    }

    /// Whether `c` can be on paper: as the printer's own letter or in a line the service draws.
    pub fn prints(&self, c: char) -> bool {
        let of_the_page = self.code_page.encode(c).is_some();
        match self.drawn {
            Which::None => of_the_page,
            Which::Lacking => of_the_page || self.mono.has(c),
            Which::All => self.mono.has(c),
        }
    }

    /// The base with the differences applied; `Err` names the bad value.
    pub fn build(base: Base, o: &Overrides) -> Result<Capabilities, String> {
        let mut caps = Capabilities::base_defaults(base);
        if let Some(n) = o.chars_per_line {
            if !CHARS_PER_LINE.contains(&n) {
                return Err(format!(
                    "chars_per_line {n} is outside {}..={}",
                    CHARS_PER_LINE.start(),
                    CHARS_PER_LINE.end()
                ));
            }
            caps.chars_per_line = n;
        }
        if let Some(name) = &o.code_page {
            let page = CodePage::parse(name).ok_or_else(|| {
                let known: Vec<&str> = CodePage::ALL.iter().map(|p| p.name()).collect();
                format!("unknown code_page `{name}` (known: {})", known.join(", "))
            })?;
            caps.code_page = page;
            caps.code_page_number = page.default_number();
        }
        if let Some(n) = o.code_page_number {
            caps.code_page_number = n;
        }
        if let Some(c) = o.cut {
            caps.cut = c;
        }
        if let Some(q) = o.qr {
            caps.qr = q;
        }
        if let Some(d) = o.drawer {
            caps.drawer = d;
        }
        Ok(caps)
    }

    /// A printer whose Windows driver draws the page (`windows_driver`): the base's width, or
    /// its own `chars_per_line`; QR and bar codes always (the service draws them); no cut and no
    /// drawer of the service's own — the driver cuts and opens a drawer by its own settings, so such items are
    /// skipped and reported. The code page is not used (the driver draws any letter).
    pub fn for_driver(base: Base, chars_per_line: Option<u16>) -> Result<Capabilities, String> {
        let o = Overrides {
            chars_per_line,
            ..Overrides::default()
        };
        let mut caps = Capabilities::build(base, &o)?;
        caps.cut = Cut::None;
        caps.qr = Qr::Native;
        caps.barcode = Barcode::Raster;
        caps.drawer = false;
        Ok(caps)
    }

    pub fn to_wire(&self) -> print_contract::Capabilities {
        print_contract::Capabilities {
            base: self.base,
            chars_per_line: self.chars_per_line,
            code_page: self.code_page.name().to_string(),
            code_page_number: self.code_page_number,
            cut: self.cut,
            qr: self.qr,
            drawer: self.drawer,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_page_without_a_number_takes_its_usual_number() {
        let o = Overrides {
            code_page: Some("cp1251".into()),
            ..Overrides::default()
        };
        let c = Capabilities::build(Base::Mm58, &o).unwrap();
        assert_eq!((c.code_page, c.code_page_number), (CodePage::Cp1251, 46));
        let o = Overrides {
            code_page: Some("cp1251".into()),
            code_page_number: Some(73),
            ..Overrides::default()
        };
        let c = Capabilities::build(Base::Mm58, &o).unwrap();
        assert_eq!(c.code_page_number, 73);
    }

    #[test]
    fn bases_differ_in_width_and_cut() {
        let a = Capabilities::base_defaults(Base::Mm58);
        let b = Capabilities::base_defaults(Base::Mm80);
        assert_eq!((a.chars_per_line, a.cut), (32, Cut::None));
        assert_eq!((b.chars_per_line, b.cut), (48, Cut::Partial));
    }

    #[test]
    fn bad_values_are_named() {
        let o = Overrides {
            chars_per_line: Some(4),
            ..Overrides::default()
        };
        assert!(Capabilities::build(Base::Mm80, &o)
            .unwrap_err()
            .contains("chars_per_line 4"));
        let o = Overrides {
            code_page: Some("cp437".into()),
            ..Overrides::default()
        };
        assert!(Capabilities::build(Base::Mm80, &o)
            .unwrap_err()
            .contains("`cp437`"));
    }
}
