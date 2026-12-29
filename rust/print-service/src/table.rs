//! A `table` item on the character grid: its columns side by side with one space between them, a cell
//! wrapped inside its column, a row as high as its highest cell. A cell that must not be broken and
//! does not fit its column goes under the row, at the right edge, as the right part of a pair does.

use print_contract::v2::{Cell, Column, TABLE_COLUMNS};
use print_contract::Align;

use crate::render::{char_len, text_lines, wrap};

/// A piece of a printed line in one weight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub bold: bool,
}

/// A printed line from its left edge to its last letter.
pub type Line = Vec<Span>;

/// What is wrong with a table whatever printer it goes to.
pub fn check(columns: &[Column], rows: &[Vec<Cell>]) -> Result<(), String> {
    if !TABLE_COLUMNS.contains(&columns.len()) {
        return Err(format!(
            "table.columns must be {} to {}, got {}",
            TABLE_COLUMNS.start(),
            TABLE_COLUMNS.end(),
            columns.len()
        ));
    }
    let mut by_share = 0;
    for (i, column) in columns.iter().enumerate() {
        let wrong = |what: &str| Err(format!("table.columns[{i}]: {what}"));
        match (column.width, column.share) {
            (Some(0), None) => return wrong("width must be above 0"),
            (None, Some(0)) => return wrong("share must be above 0"),
            (Some(_), None) => {}
            (None, Some(_)) => by_share += 1,
            _ => return wrong("it must have a width or a share, one of the two"),
        }
    }
    if by_share != 0 && by_share != columns.len() {
        return Err("table.columns: some have a width and some a share; one kind for all".into());
    }
    if rows.is_empty() {
        return Err("table.rows is empty: nothing to print".into());
    }
    match rows.iter().position(|row| row.len() != columns.len()) {
        None => Ok(()),
        Some(i) => Err(format!(
            "table.rows[{i}] has {} cells for {} columns",
            rows[i].len(),
            columns.len()
        )),
    }
}

/// The columns' widths in characters on a line of `line`: with a space between each two they are no
/// wider than it, and exactly as wide when they are shares of it.
fn widths(columns: &[Column], line: usize) -> Result<Vec<usize>, String> {
    let gaps = columns.len() - 1;
    let given = |of: fn(&Column) -> Option<u16>| -> Option<Vec<usize>> {
        let all = columns.iter().map(|c| of(c).map(usize::from));
        all.collect()
    };
    if let Some(widths) = given(|c| c.width) {
        let needed = widths.iter().sum::<usize>() + gaps;
        if needed > line {
            return Err(format!(
                "table.columns: they need {needed} characters with the spaces between them, the \
                 line has {line}"
            ));
        }
        return Ok(widths);
    }
    let shares = given(|c| c.share).unwrap_or_default();
    let whole = shares.iter().sum::<usize>().max(1);
    let room = line.saturating_sub(gaps);
    let mut widths: Vec<usize> = shares.iter().map(|share| room * share / whole).collect();
    // What the divisions left over: a character each to the first ones.
    let left = room - widths.iter().sum::<usize>();
    for width in widths.iter_mut().take(left) {
        *width += 1;
    }
    match widths.iter().position(|width| *width == 0) {
        None => Ok(widths),
        Some(i) => Err(format!(
            "table.columns[{i}]: its share of the line's {line} characters is none"
        )),
    }
}

/// The table's printed lines on a line of `line` characters.
pub fn lines(columns: &[Column], rows: &[Vec<Cell>], line: usize) -> Result<Vec<Line>, String> {
    check(columns, rows)?;
    let widths = widths(columns, line)?;
    let mut out = Vec::new();
    for row in rows {
        let whole = |(cell, width): (&Cell, &usize)| !cell.nowrap || char_len(&cell.text) <= *width;
        let under = !row.iter().zip(&widths).all(whole);
        let cells: Vec<Vec<String>> = row
            .iter()
            .zip(&widths)
            .map(|(cell, width)| match cell.nowrap {
                true if under => Vec::new(),
                true => vec![cell.text.clone()],
                false => text_lines(&cell.text, *width),
            })
            .collect();
        // Of spaces only: another character must be seen, or refused.
        let mut letters = cells.iter().flatten().flat_map(|piece| piece.chars());
        let blank = letters.all(|c| c == ' ');
        let height = if under && blank {
            0
        } else {
            cells.iter().map(Vec::len).max().unwrap_or(0)
        };
        for y in 0..height {
            let mut printed = Line::new();
            let mut left = 0;
            for (i, pieces) in cells.iter().enumerate() {
                if let Some(piece) = pieces.get(y) {
                    let free = widths[i].saturating_sub(char_len(piece));
                    let at = match columns[i].align {
                        Align::Left => left,
                        Align::Center => left + free / 2,
                        Align::Right => left + free,
                    };
                    put(&mut printed, at, piece, row[i].bold);
                }
                left += widths[i] + 1;
            }
            out.push(printed);
        }
        if under {
            out.extend(at_the_right_edge(row.iter().filter(|c| c.nowrap), line));
        }
    }
    Ok(out)
}

/// The cells that are not broken, one after another with a space between, as few lines as they take.
/// Only a cell longer than the line is broken all the same.
fn at_the_right_edge<'a>(cells: impl Iterator<Item = &'a Cell>, line: usize) -> Vec<Line> {
    let mut lines: Vec<(usize, Vec<(String, bool)>)> = Vec::new();
    for cell in cells.filter(|cell| !cell.text.is_empty()) {
        for piece in wrap(&cell.text, line) {
            let len = char_len(&piece);
            match lines.last_mut() {
                Some((used, pieces)) if *used + 1 + len <= line => {
                    *used += 1 + len;
                    pieces.push((piece, cell.bold));
                }
                _ => lines.push((len, vec![(piece, cell.bold)])),
            }
        }
    }
    let placed = lines.into_iter().map(|(used, pieces)| {
        let mut at = line - used;
        let mut printed = Line::new();
        for (piece, bold) in pieces {
            put(&mut printed, at, &piece, bold);
            at += char_len(&piece) + 1;
        }
        printed
    });
    placed.collect()
}

/// `text` from character `at` of a line that ends before it.
fn put(line: &mut Line, at: usize, text: &str, bold: bool) {
    if text.is_empty() {
        return;
    }
    let end: usize = line.iter().map(|span| char_len(&span.text)).sum();
    let gap = " ".repeat(at.saturating_sub(end));
    for (text, bold) in [(gap.as_str(), false), (text, bold)] {
        match line.last_mut() {
            Some(last) if last.bold == bold => last.text += text,
            _ if text.is_empty() => {}
            _ => line.push(Span {
                text: text.to_string(),
                bold,
            }),
        }
    }
}

/// A line's letters.
pub fn letters(line: &Line) -> String {
    line.iter().map(|span| span.text.as_str()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn share(share: u16, align: Align) -> Column {
        Column {
            share: Some(share),
            align,
            ..Column::default()
        }
    }

    fn width(width: u16) -> Column {
        Column {
            width: Some(width),
            ..Column::default()
        }
    }

    fn cell(text: &str) -> Cell {
        Cell {
            text: text.into(),
            ..Cell::default()
        }
    }

    fn money(text: &str) -> Cell {
        Cell {
            nowrap: true,
            ..cell(text)
        }
    }

    fn printed(columns: &[Column], row: Vec<Cell>, line: usize) -> Vec<String> {
        let lines = lines(columns, &[row], line).unwrap();
        lines.iter().map(letters).collect()
    }

    #[test]
    fn shares_divide_the_line_exactly() {
        for (shares, line, want) in [
            (vec![1], 32, vec![32]),
            (vec![1, 1], 32, vec![16, 15]),
            (vec![3, 1, 1], 32, vec![18, 6, 6]),
            (vec![1; 8], 48, vec![6, 5, 5, 5, 5, 5, 5, 5]),
            (vec![1; 8], 16, vec![2, 1, 1, 1, 1, 1, 1, 1]),
        ] {
            let columns: Vec<Column> = shares.iter().map(|s| share(*s, Align::Left)).collect();
            assert_eq!(widths(&columns, line).unwrap(), want, "{shares:?}");
        }
        let thin = [share(1000, Align::Left), share(1, Align::Left), width(1)];
        assert!(widths(&thin[..2], 32).unwrap_err().contains("columns[1]"));
    }

    #[test]
    fn a_cell_wraps_inside_its_column() {
        let columns = [
            share(1, Align::Left),
            share(1, Align::Center),
            share(1, Align::Right),
        ];
        let row = vec![cell("one two three"), cell("ab"), cell("x\nyy")];
        let want = ["one     ab       x", "two             yy", "three"];
        // 16 characters for three columns: 6, 5, 5.
        assert_eq!(printed(&columns, row, 18), want);
    }

    #[test]
    fn a_sum_that_does_not_fit_goes_under_its_row() {
        let columns = [width(8), width(5), width(5)];
        let fits = vec![cell("Coffee"), money("2"), money("50.00")];
        assert_eq!(printed(&columns, fits, 20), ["Coffee   2     50.00"]);
        let long = vec![cell("Coffee with milk"), money("2"), money("1 250.00")];
        let want = ["Coffee", "with", "milk", "          2 1 250.00"];
        assert_eq!(printed(&columns, long, 20), want);
        // Nothing else in the row: no empty line above.
        let alone = vec![cell(""), money(""), money("1 250.00")];
        assert_eq!(printed(&columns, alone, 20), ["            1 250.00"]);
        // A character that is not seen is not lost on the way to its refusal.
        let tab = vec![cell("\t"), money(""), money("1 250.00")];
        assert_eq!(printed(&columns, tab, 20)[0], "\t");
        // Longer than the line itself.
        let longest = vec![cell("a"), money("2"), money(&"9".repeat(21))];
        let nines = "9".repeat(20);
        let one = format!("{}9", " ".repeat(19));
        let two = format!("{}2", " ".repeat(19));
        assert_eq!(
            printed(&columns, longest, 20),
            ["a".to_string(), two, nines, one]
        );
    }

    #[test]
    fn only_the_bold_cells_are_bold() {
        let bold = |text: &str| Cell {
            bold: true,
            ..cell(text)
        };
        let columns = [width(3), width(3), width(3)];
        let line = &lines(&columns, &[vec![bold("a"), bold("b"), cell("c")]], 20).unwrap()[0];
        let spans: Vec<(&str, bool)> = line.iter().map(|s| (s.text.as_str(), s.bold)).collect();
        assert_eq!(
            spans,
            [("a", true), ("   ", false), ("b", true), ("   c", false)]
        );
    }

    #[test]
    fn a_wrong_table_is_named() {
        let rows = |n: usize| vec![vec![cell("x"); n]];
        let both = Column {
            share: Some(1),
            ..width(1)
        };
        for (columns, rows, why) in [
            (vec![], rows(0), "table.columns must be 1 to 8, got 0"),
            (vec![width(1); 9], rows(9), "1 to 8, got 9"),
            (vec![width(1), width(0)], rows(2), "columns[1]: width"),
            (vec![share(0, Align::Left)], rows(1), "columns[0]: share"),
            (vec![Column::default()], rows(1), "a width or a share"),
            (vec![both], rows(1), "a width or a share"),
            (vec![width(1), share(1, Align::Left)], rows(2), "one kind"),
            (vec![width(1)], vec![], "table.rows is empty"),
            (vec![width(1)], rows(2), "rows[0] has 2 cells for 1"),
            (vec![width(8), width(8)], rows(2), "need 17 characters"),
        ] {
            let e = lines(&columns, &rows, 16).unwrap_err();
            assert!(e.contains(why), "{e}");
        }
        assert!(lines(&[width(8), width(8)], &rows(2), 17).is_ok());
    }
}
