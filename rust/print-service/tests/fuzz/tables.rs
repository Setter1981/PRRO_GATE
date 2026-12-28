//! What the contract says a `table` is on paper, character by character.

use print_contract::v2::{Cell, Column};
use print_contract::Align;

/// A printed line: its characters, and which of them are bold.
pub type Printed = Vec<(char, bool)>;

pub fn text_of(line: &[(char, bool)]) -> String {
    line.iter().map(|(c, _)| c).collect()
}

/// The widths of the columns on a line of `line` characters; `None`: they do not fit it.
pub fn widths(columns: &[Column], line: usize) -> Option<Vec<usize>> {
    let room = line.checked_sub(columns.len() - 1)?;
    let shares: usize = columns.iter().flat_map(|c| c.share).map(usize::from).sum();
    let of_column = |c: &Column| match (c.width, c.share) {
        (Some(width), _) => usize::from(width),
        (_, Some(share)) => room * usize::from(share) / shares,
        _ => 0,
    };
    let mut widths: Vec<usize> = columns.iter().map(of_column).collect();
    let mut left = room.checked_sub(widths.iter().sum())?;
    if shares > 0 {
        for width in &mut widths {
            if left > 0 {
                *width += 1;
                left -= 1;
            }
        }
    }
    (!widths.contains(&0)).then_some(widths)
}

/// `text` in lines of `width`: one that fits is as it is; of another the words, each on the line of
/// the one before it if it fits there; a longer word begins a line and is cut.
fn wrapped(text: &str, width: usize) -> Vec<String> {
    let len = |s: &str| s.chars().count();
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        if len(paragraph) <= width {
            lines.push(paragraph.to_string());
            continue;
        }
        let mut line = String::new();
        for word in paragraph.split(' ').filter(|w| !w.is_empty()) {
            if len(&line) + 1 + len(word) <= width && !line.is_empty() {
                line.push(' ');
                line += word;
                continue;
            }
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            for c in word.chars() {
                if len(&line) == width {
                    lines.push(std::mem::take(&mut line));
                }
                line.push(c);
            }
        }
        lines.push(line);
    }
    lines
}

/// `text` on `line` from its character `at`.
fn put(line: &mut Printed, at: usize, text: &str, bold: bool) {
    if !text.is_empty() {
        line.resize(at, (' ', false));
        line.extend(text.chars().map(|c| (c, bold)));
    }
}

/// The table on a line of `line` characters, which it fits.
pub fn on_paper(columns: &[Column], rows: &[Vec<Cell>], line: usize) -> Vec<Printed> {
    let widths = widths(columns, line).unwrap();
    let len = |s: &str| s.chars().count();
    let mut paper = Vec::new();
    for row in rows {
        let broken = |(cell, width): (&Cell, &usize)| cell.nowrap && len(&cell.text) > *width;
        let under = row.iter().zip(&widths).any(broken);
        let beside: Vec<Vec<String>> = row
            .iter()
            .zip(&widths)
            .map(|(cell, width)| {
                if cell.nowrap && under {
                    Vec::new()
                } else {
                    wrapped(&cell.text, *width)
                }
            })
            .collect();
        let mut lines = vec![Printed::new(); beside.iter().map(Vec::len).max().unwrap()];
        let mut left = 0;
        for (i, pieces) in beside.iter().enumerate() {
            for (printed, piece) in lines.iter_mut().zip(pieces) {
                let free = widths[i] - len(piece);
                let before = match columns[i].align {
                    Align::Left => 0,
                    Align::Center => free / 2,
                    Align::Right => free,
                };
                put(printed, left + before, piece, row[i].bold);
            }
            left += widths[i] + 1;
        }
        if under && lines.iter().flatten().all(|(c, _)| *c == ' ') {
            lines.clear();
        }
        paper.extend(lines);
        if under {
            paper.extend(under_it(row, line));
        }
    }
    paper
}

/// The cells of `row` that are not broken, together at the right edge.
fn under_it(row: &[Cell], line: usize) -> Vec<Printed> {
    let mut lines = Vec::new();
    let mut last = Printed::new();
    for cell in row.iter().filter(|c| c.nowrap && !c.text.is_empty()) {
        for piece in wrapped(&cell.text, line) {
            let piece: Printed = piece.chars().map(|c| (c, cell.bold)).collect();
            if !last.is_empty() && last.len() + 1 + piece.len() <= line {
                last.push((' ', false));
            } else if !last.is_empty() {
                lines.push(std::mem::take(&mut last));
            }
            last.extend(piece);
        }
    }
    lines.push(last);
    for printed in &mut lines {
        let free = line - printed.len();
        printed.splice(0..0, (0..free).map(|_| (' ', false)));
    }
    lines
}
