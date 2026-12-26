//! What a register's header must hold (order No. 13, form rows 1-4: the business's name, the
//! point's name and address, a tax number) — the ONE predicate behind both the refusal of a header
//! with an empty field (`admin_w4_z0`: adding a register, `set-header`) and the status sign
//! `HEADER_INCOMPLETE` (`register_health::header_incomplete`), so the two never disagree.

use std::borrow::Cow;

use thiserror::Error;

use crate::db::repositories::fiscal_number_config::{self, FnConfig, NewFnConfig};
use crate::xml::cp1251::{document_text, TextFault, TextKind};

/// A requisite of the header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderField {
    OrgName,
    PointName,
    Address,
    TaxNumber,
}

impl HeaderField {
    /// The field in words, for the command line's refusals.
    pub fn words(self) -> &'static str {
        match self {
            HeaderField::OrgName => "the business's name",
            HeaderField::PointName => "the point's name",
            HeaderField::Address => "the point's address",
            HeaderField::TaxNumber => "the tax number",
        }
    }
}

/// The five values of a register's header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderValues<'a> {
    pub org_name: Option<&'a str>,
    pub point_name: Option<&'a str>,
    pub address: Option<&'a str>,
    pub tax_number: &'a str,
    pub vat_number: Option<&'a str>,
}

impl<'a> From<&'a FnConfig> for HeaderValues<'a> {
    fn from(r: &'a FnConfig) -> Self {
        HeaderValues {
            org_name: r.org_name.as_deref(),
            point_name: r.point_name.as_deref(),
            address: r.org_address.as_deref(),
            tax_number: &r.tax_number,
            vat_number: r.vat_payer_inn.as_deref(),
        }
    }
}

impl<'a> From<&'a NewFnConfig> for HeaderValues<'a> {
    fn from(r: &'a NewFnConfig) -> Self {
        HeaderValues {
            org_name: r.org_name.as_deref(),
            point_name: r.point_name.as_deref(),
            address: r.org_address.as_deref(),
            tax_number: &r.tax_number,
            vat_number: r.vat_payer_inn.as_deref(),
        }
    }
}

impl HeaderValues<'_> {
    /// THE predicate: the requisites that are empty (absent and blank alike), in the order they
    /// are printed. The tax number counts as empty when the header would show no number at all:
    /// neither it nor the VAT number (`fiscal_number_config::header_tn`).
    pub fn empty_fields(&self) -> Vec<HeaderField> {
        let blank = |v: Option<&str>| v.is_none_or(|v| v.trim().is_empty());
        let number = fiscal_number_config::header_tn(self.tax_number, self.vat_number);
        [
            (HeaderField::OrgName, blank(self.org_name)),
            (HeaderField::PointName, blank(self.point_name)),
            (HeaderField::Address, blank(self.address)),
            (HeaderField::TaxNumber, blank(Some(number))),
        ]
        .into_iter()
        .filter_map(|(field, empty)| empty.then_some(field))
        .collect()
    }

    /// The three texts as they are kept and printed ([`document_text`]: a line break in an address
    /// is a space), or the refusal of a header with an empty requisite or with a character a
    /// document cannot hold. The first field at fault is named. The digits of the two numbers are
    /// checked by `admin_w4_z0::check_register_header`.
    pub fn check_texts(&self) -> Result<HeaderTexts, HeaderRefusal> {
        if let Some(field) = self.empty_fields().first() {
            return Err(HeaderRefusal::Empty(*field));
        }
        let text = |field, text: Option<&str>| {
            document_text(TextKind::Free, text.unwrap_or_default())
                .map(Cow::into_owned)
                .map_err(|fault| match fault {
                    TextFault::NotInCp1251(character) => {
                        HeaderRefusal::Character { field, character }
                    }
                    TextFault::Control(character) => HeaderRefusal::Control { field, character },
                })
        };
        Ok(HeaderTexts {
            org_name: text(HeaderField::OrgName, self.org_name)?,
            point_name: text(HeaderField::PointName, self.point_name)?,
            address: text(HeaderField::Address, self.address)?,
        })
    }
}

/// The header's texts, checked ([`HeaderValues::check_texts`]): what a setter writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderTexts {
    pub org_name: String,
    pub point_name: String,
    pub address: String,
}

/// Why a header is refused. The text starts with the refusal's stable name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum HeaderRefusal {
    #[error("HEADER_FIELD_EMPTY: {} is empty — receipts and reports must carry it", .0.words())]
    Empty(HeaderField),
    #[error(
        "HEADER_FIELD_NOT_CP1251: {} has the character {character:?} (U+{:04X}), which \
         windows-1251 does not have",
        .field.words(), *.character as u32
    )]
    Character { field: HeaderField, character: char },
    #[error(
        "HEADER_FIELD_CONTROL_CHARACTER: {} has the control character U+{:04X}",
        .field.words(), *.character as u32
    )]
    Control { field: HeaderField, character: char },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn whole() -> HeaderValues<'static> {
        HeaderValues {
            org_name: Some("ТОВ «Вигадана»"),
            point_name: Some("Кіоск"),
            address: Some("м. Умовне, вул. Вигадана, 1"),
            tax_number: "12345678",
            vat_number: None,
        }
    }

    /// Every field alone, absent, empty and blank: named by the predicate, and refused by name.
    #[test]
    fn an_empty_field_is_named_and_refused() {
        assert_eq!(whole().empty_fields(), []);
        let kept = HeaderTexts {
            org_name: "ТОВ «Вигадана»".into(),
            point_name: "Кіоск".into(),
            address: "м. Умовне, вул. Вигадана, 1".into(),
        };
        assert_eq!(whole().check_texts(), Ok(kept));
        for empty in [None, Some(""), Some(" \t ")] {
            let cases = [
                (
                    HeaderField::OrgName,
                    HeaderValues {
                        org_name: empty,
                        ..whole()
                    },
                ),
                (
                    HeaderField::PointName,
                    HeaderValues {
                        point_name: empty,
                        ..whole()
                    },
                ),
                (
                    HeaderField::Address,
                    HeaderValues {
                        address: empty,
                        ..whole()
                    },
                ),
                (
                    HeaderField::TaxNumber,
                    HeaderValues {
                        tax_number: empty.unwrap_or_default(),
                        ..whole()
                    },
                ),
            ];
            for (field, header) in cases {
                assert_eq!(header.empty_fields(), [field], "{empty:?}");
                assert_eq!(header.check_texts(), Err(HeaderRefusal::Empty(field)));
            }
        }
    }

    /// The VAT number stands for the tax number on the print, a blank one does not.
    #[test]
    fn the_vat_number_alone_is_a_number() {
        let vat = |vat_number| HeaderValues {
            tax_number: " ",
            vat_number,
            ..whole()
        };
        assert_eq!(vat(Some("123456789012")).empty_fields(), []);
        assert_eq!(vat(Some(" ")).empty_fields(), [HeaderField::TaxNumber]);
    }

    #[test]
    fn a_character_outside_windows_1251_is_refused_with_its_field() {
        let refused = |field| {
            Err(HeaderRefusal::Character {
                field,
                character: '→',
            })
        };
        let text = Some("Кіоск → 2");
        let mut h = whole();
        h.org_name = text;
        assert_eq!(h.check_texts(), refused(HeaderField::OrgName));
        let mut h = whole();
        h.point_name = text;
        assert_eq!(h.check_texts(), refused(HeaderField::PointName));
        let mut h = whole();
        h.address = text;
        assert_eq!(h.check_texts(), refused(HeaderField::Address));
        h.address = Some("м. Умовне\u{7}");
        let control = HeaderRefusal::Control {
            field: HeaderField::Address,
            character: '\u{7}',
        };
        assert_eq!(h.check_texts(), Err(control));
        assert_eq!(
            control.to_string(),
            "HEADER_FIELD_CONTROL_CHARACTER: the point's address has the control character U+0007"
        );
    }

    /// White space of a text copied from elsewhere is no fault: a space in each of the three.
    #[test]
    fn a_line_break_or_a_tab_is_kept_as_a_space() {
        let header = HeaderValues {
            org_name: Some("ТОВ\t«Вигадана»"),
            point_name: Some("Кіоск\n2"),
            address: Some("м. Умовне,\r\nвул. Вигадана, 1"),
            ..whole()
        };
        let kept = HeaderTexts {
            org_name: "ТОВ «Вигадана»".into(),
            point_name: "Кіоск 2".into(),
            address: "м. Умовне, вул. Вигадана, 1".into(),
        };
        assert_eq!(header.check_texts(), Ok(kept));
    }

    #[test]
    fn a_refusal_names_itself_and_the_field() {
        assert_eq!(
            HeaderRefusal::Empty(HeaderField::PointName).to_string(),
            "HEADER_FIELD_EMPTY: the point's name is empty — receipts and reports must carry it"
        );
        assert_eq!(
            HeaderRefusal::Character {
                field: HeaderField::Address,
                character: '→',
            }
            .to_string(),
            "HEADER_FIELD_NOT_CP1251: the point's address has the character '→' (U+2192), which \
             windows-1251 does not have"
        );
    }
}
