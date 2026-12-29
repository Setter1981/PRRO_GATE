//! Lane D: a receipt whose letters the service draws, all of them or where the page lacks one. The bytes
//! are read back beside the preview, line by line: what is a picture, how large, and whether it had to be
//! one. (That the preview has the lines the job asks for is lane R's matter.) What is refused is what the
//! same job is refused for on a printer with its own letters.

use std::collections::VecDeque;

use print_contract::v2::label::TextRender;
use print_contract::v2::{
    Double, Images, Item, Outcome, PreviewKind, PreviewLine, Profile, Unencodable,
};
use print_service::codepage::CodePage;
use print_service::plan::qr_matrix;
use proptest::prelude::*;
use proptest::sample::select;

use crate::codes::QR_QUIET;
use crate::common::{check_met, ok, seeds, virtually, Tally, Verdict};
use crate::jobs::{has, items_2, profile_2, Sheet};
use crate::paper::{read, Dots, Token};
use crate::receipt::print;
use crate::tables::text_of;

/// The dots of the letters of the usual height.
const LINE: usize = 24;

/// What was met on a paper.
#[derive(Default)]
struct Met {
    drawn: usize,
    printed: usize,
    of_columns: bool,
    enlarged: bool,
    inverse: bool,
    condensed: bool,
}

/// How many times as wide and as high the letters of `line` are.
fn times(line: &PreviewLine) -> (usize, usize) {
    let [wide, high] = line.scale.unwrap_or(match line.double {
        None | Some(Double::Unknown) => [1, 1],
        Some(Double::Height) => [1, 2],
        Some(Double::Width) => [2, 1],
        Some(Double::Both) => [2, 2],
    });
    (wide.into(), high.into())
}

/// How high the picture of `line` is.
fn height(line: &PreviewLine) -> Result<usize, String> {
    match line.kind {
        PreviewKind::Text => Ok(LINE * times(line).1),
        PreviewKind::Image => {
            let size = line.text.trim_end_matches(']').split_once('x');
            let rows = size.and_then(|(_, rows)| rows.parse().ok());
            rows.ok_or_else(|| format!("an image without a size: {line:?}"))
        }
        PreviewKind::Qr => {
            let modules = qr_matrix(&line.text)?.width as usize + 2 * QR_QUIET;
            Ok(modules * usize::from(line.size.unwrap_or(0)))
        }
        PreviewKind::Barcode => Ok(line.height.unwrap_or(0).into()),
        _ => Err(format!("a picture for {line:?}")),
    }
}

/// The letters of a drawn `line` have room on the paper, and as much black as letters have.
fn is_a_line(picture: &Dots, line: &PreviewLine, sheet: &Sheet) -> Verdict {
    let chars = if line.condensed {
        sheet.condensed
    } else {
        sheet.width
    };
    let one = sheet.dots / chars;
    let (wide, high) = times(line);
    let count = line.text.chars().count();
    let ends = one * wide * count;
    ok(ends <= sheet.dots, || format!("{ends} dots of {line:?}"))?;
    let black: usize = picture.iter().flatten().filter(|dot| **dot).count();
    let place = ends * LINE * high;
    if line.inverse {
        // The fullest letters there are, a box drawn black, leave nothing of it.
        let boxes = |c: char| ('\u{2500}'..='\u{25FF}').contains(&c);
        let fair = one < 6 || line.text.chars().any(boxes) || black * 2 >= place;
        ok(fair, || format!("{black} of {place} black: {line:?}"))
    } else {
        let letters = line.text.chars().filter(char::is_ascii_alphanumeric);
        let least = if one < 6 { 0 } else { letters.count() };
        ok(black >= least, || format!("{black} dots of {line:?}"))
    }
}

/// `bytes` beside `lines`, the preview of the same job.
fn walk(bytes: &[u8], lines: &[PreviewLine], sheet: &Sheet, all: bool) -> Result<Met, String> {
    let mut met = Met::default();
    let mut tokens: VecDeque<Token> = read(bytes, sheet.page)?.into();
    let mut lines = lines.iter();
    // The next line; `None`: of whatever kind.
    let mut next = |kind: Option<PreviewKind>| {
        let line = lines.next();
        let line = line.filter(|line| kind.is_none_or(|kind| line.kind == kind));
        line.ok_or_else(|| format!("there is no line here, of {kind:?}"))
    };
    let lacks = |text: &str| text.chars().any(|c| !has(sheet.page, c));
    while let Some(token) = tokens.pop_front() {
        let printed = match token {
            Token::Line(text) => text,
            Token::Marked(line) => text_of(&line),
            Token::Feed(count) => {
                for _ in 0..count {
                    next(Some(PreviewKind::Text))?;
                }
                continue;
            }
            Token::Qr { .. } => {
                next(Some(PreviewKind::Qr))?;
                continue;
            }
            Token::Barcode { text, .. } => {
                next(Some(PreviewKind::Barcode))?;
                if text {
                    next(Some(PreviewKind::Text))?;
                }
                continue;
            }
            Token::Logo(..) => {
                next(Some(PreviewKind::Logo))?;
                continue;
            }
            Token::Raster(_) | Token::Columns(_) => {
                tokens.push_front(token);
                let line = next(None)?;
                let wanted = height(line)?;
                let columns = matches!(tokens.front(), Some(Token::Columns(_)));
                let picture = picture(&mut tokens, wanted)?;
                let across = if columns {
                    sheet.dots
                } else {
                    sheet.dots.next_multiple_of(8)
                };
                let wide = picture[0].len();
                ok(wide <= across, || format!("{wide} dots on {across}"))?;
                if line.kind == PreviewKind::Text {
                    let text = &line.text;
                    ok(all || lacks(text), || format!("drawn for nothing: {text:?}"))?;
                    ok(wide == across, || format!("{wide} dots, not {across}"))?;
                    is_a_line(&picture, line, sheet)?;
                    met.drawn += 1;
                    met.of_columns |= columns;
                    met.enlarged |= times(line) != (1, 1);
                    met.inverse |= line.inverse;
                    met.condensed |= line.condensed;
                }
                continue;
            }
            _ => continue,
        };
        let line = next(Some(PreviewKind::Text))?;
        ok(line.text == printed, || {
            format!("{printed:?} instead of {:?}", line.text)
        })?;
        ok(!all && !lacks(&printed), || {
            format!("not drawn: {printed:?}")
        })?;
        met.printed += 1;
    }
    let left = lines.count();
    ok(left == 0, || format!("{left} lines are not on paper"))?;
    Ok(met)
}

/// The bands of a picture of so many rows.
fn picture(tokens: &mut VecDeque<Token>, rows: usize) -> Result<Dots, String> {
    let mut picture = Dots::new();
    while picture.len() < rows {
        match tokens.pop_front() {
            Some(Token::Raster(band)) => picture.extend(band),
            Some(Token::Columns(band)) => {
                picture.extend(band);
                // The rows beyond its last one are blank.
                if picture.len() >= rows {
                    let blank = picture[rows..].iter().flatten().all(|dot| !dot);
                    ok(blank, || format!("more than {rows} rows"))?;
                    picture.truncate(rows);
                }
            }
            other => Err(format!("{other:?} in a picture of {rows} rows"))?,
        }
    }
    ok(picture.len() == rows, || {
        format!("{} rows instead of {rows}", picture.len())
    })?;
    Ok(picture)
}

/// A profile of a printer whose letters the service draws, all of them or some.
fn drawing() -> impl Strategy<Value = (Profile, bool)> {
    let unencodable = select(&[None, Some(Unencodable::Refuse), Some(Unencodable::Draw)][..]);
    let page = select(CodePage::ALL.to_vec());
    let bold = select(&[None, Some("mono")][..]);
    (profile_2(), any::<bool>(), unencodable, page, bold).prop_map(|(p, all, other, page, bold)| {
        let render = [TextRender::Printer, TextRender::Service][usize::from(all)];
        let profile = Profile {
            code_page: Some(page.name().into()),
            image: p.image.filter(|image| *image == Images::Picture),
            text: Some(render),
            text_font_bold: bold.map(String::from),
            unencodable: if all { other } else { Some(Unencodable::Draw) },
            ..p
        };
        (profile, all)
    })
}

/// Why a job was refused, as far as the page has no part in it.
type Why = (Option<String>, Option<usize>);

/// The same job on a printer with letters of its own.
fn refused_with_its_own_letters(
    items: &[Item],
    beep: bool,
    profile: &Profile,
) -> Result<Why, String> {
    let own = Profile {
        text: None,
        text_font_bold: None,
        unencodable: Some(Unencodable::Substitute),
        ..profile.clone()
    };
    let done = virtually(print(items, beep, &own))?;
    ok(done.bytes.is_none(), || "it is printed then".to_string())?;
    Ok((done.answer.reason_code, done.answer.item_index))
}

#[test]
fn a_drawn_receipt_has_every_line_and_none_beyond_the_paper() {
    let cases = (items_2(), any::<bool>(), drawing());
    let tallies = [
        Tally::of("a receipt with all its lines drawn", 16),
        Tally::of("drawn lines among the printer's own", 16),
        Tally::of("lines sent as column images", 16),
        Tally::of("drawn letters enlarged", 32),
        Tally::of("drawn letters white on black", 64),
        Tally::of("drawn letters of the small font", 64),
        Tally::of("a refusal", 64),
    ];
    let all: Vec<&Tally> = tallies.iter().collect();
    check_met(
        seeds!("drawn_lines"),
        cases,
        &all,
        |(items, beep, (profile, all))| {
            let done = virtually(print(items, *beep, profile))?;
            let sheet = Sheet::from(profile);
            let answer = &done.answer;
            tallies[6].when(done.bytes.is_none());
            let met = if let Some(bytes) = &done.bytes {
                let preview = done.preview.as_ref().map_err(|e| format!("{e:?}"))?;
                walk(bytes, &preview.lines, &sheet, *all)?
            } else {
                ok(answer.outcome == Outcome::Refused, || format!("{answer:?}"))?;
                let why = (answer.reason_code.clone(), answer.item_index);
                let own = refused_with_its_own_letters(items, *beep, profile)?;
                ok(why == own, || format!("{why:?}, and else {own:?}"))?;
                Met::default()
            };
            tallies[0].when(*all && met.drawn > 0);
            tallies[1].when(!*all && met.drawn > 0 && met.printed > 0);
            tallies[2].when(met.of_columns);
            tallies[3].when(met.enlarged);
            tallies[4].when(met.inverse);
            tallies[5].when(met.condensed);
            // What a font of the service has is never replaced.
            let told = answer.substituted.as_ref();
            let told = told.map_or("", |s| &s.characters);
            let own = told.chars().find(|c| "іїєґІЇЄҐʼ«»№₴€…–—".contains(*c));
            ok(own.is_none(), || format!("replaced: {told}"))
        },
    );
}
