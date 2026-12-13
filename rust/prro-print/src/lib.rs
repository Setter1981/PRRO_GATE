//! Receipt printing, slice L — the single place where a printed document's lines are decided.
//!
//! The crate turns a **document view** ([`Document`], one variant per document kind) plus the
//! register's **profile** ([`RegisterProfile`]) into an ordered list of typed [`PrintItem`]s
//! ([`layout`]), and renders those items as fixed-width text for any width from 18 to 64
//! characters ([`render_text`]). It also builds the tax service's **check link** that the QR
//! code carries ([`check_link`]).
//!
//! Every later route — the print block in the answer to the cash-register software, the admin
//! print page, a future printer service — only *delivers* what this crate produces; none of
//! them decides a line of its own.
//!
//! Posture: pure. No I/O, no clock, no globals, no floating point, no hash-map iteration — the
//! same input gives the same items and the same bytes. The crate does not depend on the
//! gateway crate: it has its own plain input types, and the next slice maps the ledger onto
//! them.
//!
//! What is deliberately NOT here: QR image rendering (an item carries the link string only),
//! a logo (not in this version), code pages / ESC/POS bytes, printer choice, auto-print. The
//! operator's choices are fields of [`RegisterProfile`] / [`LayoutOptions`] with the decided
//! defaults; the product name (row 35) has none and must be set by a production profile.

mod labels;
mod layout;
mod link;
mod model;
mod text;

pub use layout::{layout, link_for, LayoutError, LayoutOptions};
pub use link::{check_link, CABINET_CHECK_URL, LINK_MAC_ON_ONLINE, LINK_TIME_WITH_SECONDS};
pub use model::{
    AdvanceTotals, CashAdvance, DocNumber, Document, Line, LocalDate, LocalDateTime, PayClass,
    Payment, PeriodReport, Receipt, RegisterProfile, ReportPayment, ReportSection, ShiftReport,
    Slip, Stamp, TaxKind, TaxLine, TaxRate, ZRef,
};
pub use text::{
    money, qr_after_line, quantity, render_item, render_text, Align, Paper, PrintItem, Width,
};
