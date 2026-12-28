//! What is done to a job's items before they are laid out, so that a receipt is printed rather than
//! refused: a character the printer lacks is replaced ([`crate::substitute`]), a QR code that is
//! too wide for the paper is made smaller, and one that still is, like a bar code, becomes text.
//! Each item stays at its place in the job. What was done is told in the answer ([`Notes`]).

use print_contract::v2::{Beep, Item, Unencodable};
use print_contract::{Align, Size, MAX_QR_DATA_BYTES};

use crate::caps::Capabilities;
use crate::plan::qr_matrix;
use crate::render::{barcode_size, is_drawn, Frame, QR_SIZES};
use crate::substitute::Substituted;
use crate::{picture, render};

/// How the paper differs from what the job asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Notes {
    pub substituted: Substituted,
    /// The smallest size a QR code was drawn at instead of the one asked.
    pub qr_size_used: Option<u8>,
    pub qr_as_text: bool,
    pub barcode_as_text: bool,
    pub beep_unsupported: bool,
}

/// `items` as a printer with `caps` can print them (`drawn`: by its Windows driver). An item that is
/// not valid is left as it is: the layout refuses it.
pub fn fit(
    items: &[Item],
    caps: &Capabilities,
    frame: &Frame,
    unencodable: Unencodable,
    drawn: bool,
) -> (Vec<Item>, Notes) {
    let prints = |c| {
        if drawn {
            is_drawn(c)
        } else {
            caps.code_page.encode(c).is_some()
        }
    };
    let mut notes = Notes {
        beep_unsupported: frame.beep && caps.beep == Beep::None,
        ..Notes::default()
    };
    let mut fitted = Vec::with_capacity(items.len());
    for item in items {
        fitted.push(match item {
            Item::Qr { data, size } if caps.picture.is_some() => {
                let asked = size.unwrap_or(caps.qr_size);
                qr(data, asked, caps, &prints, &mut notes).unwrap_or_else(|| item.clone())
            }
            Item::Barcode { data, .. } if barcode_size(data, caps).is_none() => {
                notes.barcode_as_text = true;
                text(data.clone())
            }
            _ if unencodable == Unencodable::Substitute => {
                notes.substituted.item(item, caps.chars_per_line, &prints)
            }
            _ => item.clone(),
        });
    }
    (fitted, notes)
}

/// The QR code the service draws, at the size it fits at, or its data as text; `None`: it is not a
/// valid one.
fn qr(
    data: &str,
    asked: u8,
    caps: &Capabilities,
    prints: &dyn Fn(char) -> bool,
    notes: &mut Notes,
) -> Option<Item> {
    if data.is_empty() || data.len() > MAX_QR_DATA_BYTES || !QR_SIZES.contains(&asked) {
        return None;
    }
    let code = qr_matrix(data).ok()?;
    let Some(size) = picture::qr_size(code.width, asked, caps.dots_per_line) else {
        notes.qr_as_text = true;
        return Some(text(notes.substituted.data(data, prints)));
    };
    if size != asked {
        notes.qr_size_used = Some(notes.qr_size_used.map_or(size, |s| s.min(size)));
    }
    // Laid out at this size, whatever the profile's is.
    Some(Item::Qr {
        data: data.to_string(),
        size: Some(size),
    })
}

fn text(text: String) -> Item {
    Item::Text {
        text,
        align: Align::Left,
        bold: false,
        size: Size::Normal,
        condensed: false,
    }
}

/// A job made ready: laid out, and as bytes unless a driver draws it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ready {
    pub layout: render::Layout,
    /// Empty when the printer's Windows driver draws the page.
    pub bytes: Vec<u8>,
    pub notes: Notes,
}

/// Fit `items` and lay them out: what a print sends, and what a preview shows.
pub fn ready(
    items: &[Item],
    caps: &Capabilities,
    frame: &Frame,
    unencodable: Unencodable,
    drawn: bool,
) -> Result<Ready, render::Refusal> {
    let (items, notes) = fit(items, caps, frame, unencodable, drawn);
    let (bytes, layout) = if drawn {
        let layout = render::drawing_layout_framed(&items, caps, frame)?;
        (Vec::new(), layout)
    } else {
        render::render_framed(&items, caps, frame)?
    };
    Ok(Ready {
        layout,
        bytes,
        notes,
    })
}
