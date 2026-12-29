//! `POST /v2/preview`: a job's layout as the lines of an answer.

use print_contract::v2::{Double, PreviewKind, PreviewLine};
use print_contract::{Align, Size};

use crate::render::{Block, Layout};
use crate::table::{letters, Span};

/// What `layout` puts on paper, from top to bottom.
pub fn lines(layout: &Layout) -> Vec<PreviewLine> {
    let mut out = Vec::new();
    for block in &layout.blocks {
        match block {
            Block::Lines {
                align,
                bold,
                size,
                condensed,
                look,
                lines,
                ..
            } => out.extend(lines.iter().map(|line| PreviewLine {
                scale: look.scale.map(|(width, height)| [width, height]),
                underline: look.underline,
                inverse: look.inverse,
                align: *align,
                bold: *bold,
                double: match size {
                    Size::Normal => None,
                    Size::DoubleHeight => Some(Double::Height),
                    Size::DoubleWidth => Some(Double::Width),
                    Size::Double => Some(Double::Both),
                },
                condensed: condensed.is_some(),
                ..entry(PreviewKind::Text, line)
            })),
            Block::Table {
                condensed, lines, ..
            } => out.extend(lines.iter().map(|line| {
                let gap = |span: &Span| !span.bold && span.text.chars().all(|c| c == ' ');
                let mut cells = line.iter().filter(|span| !gap(span)).peekable();
                PreviewLine {
                    bold: cells.peek().is_some() && cells.all(|span| span.bold),
                    condensed: condensed.is_some(),
                    ..entry(PreviewKind::Text, &letters(line))
                }
            })),
            Block::Image { align, picture } => out.push(PreviewLine {
                align: *align,
                ..entry(
                    PreviewKind::Image,
                    &format!("[image {}x{}]", picture.width(), picture.height()),
                )
            }),
            Block::Logo { number } => out.push(PreviewLine {
                align: Align::Center,
                ..entry(PreviewKind::Logo, &format!("[logo {number}]"))
            }),
            Block::Rule { line, .. } => out.push(entry(PreviewKind::Text, line)),
            Block::Qr { data, size, .. } => out.push(PreviewLine {
                align: Align::Center,
                size: Some(*size),
                ..entry(PreviewKind::Qr, data)
            }),
            Block::Barcode {
                data,
                size,
                height,
                text,
                ..
            } => {
                out.push(PreviewLine {
                    align: Align::Center,
                    size: Some(*size),
                    height: Some(*height),
                    ..entry(PreviewKind::Barcode, data)
                });
                out.extend(text.iter().map(|line| PreviewLine {
                    align: Align::Center,
                    ..entry(PreviewKind::Text, line)
                }));
            }
            Block::Feed { lines } => {
                out.extend((0..*lines).map(|_| entry(PreviewKind::Text, "")));
            }
            // The code pages are a test sheet's, which has no preview.
            Block::Beep | Block::Cut { .. } | Block::Drawer | Block::CodePages => {}
        }
    }
    out
}

/// A plain line, or a plain place of a code.
fn entry(kind: PreviewKind, text: &str) -> PreviewLine {
    PreviewLine {
        kind,
        text: text.to_string(),
        align: Align::Left,
        bold: false,
        scale: None,
        underline: false,
        inverse: false,
        double: None,
        condensed: false,
        size: None,
        height: None,
    }
}
