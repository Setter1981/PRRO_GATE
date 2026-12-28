//! Lane R: what is on paper. A job goes through the service to a fake printer; its bytes are read
//! back by [`crate::paper`] and held against the job, item by item. The same job is laid out and
//! planned for a Windows driver's page too.
//!
//! What cannot be checked here: what GDI makes of the plan (the glyphs it draws, a font it puts in
//! another's place), and what a printer makes of the commands.

use std::cell::Cell;
use std::collections::VecDeque;

use print_contract::v2::{JobAnswer, Outcome, Profile, Unencodable};
use print_contract::{reason, Align, Base, Cut, Item, Size};
use print_service::caps::Capabilities;
use print_service::plan::{mm10_to_px, plan, Cmd, Grid, PageInfo, Plan, PlanError, MIN_CELL};
use print_service::printers::Registry;
use print_service::render::{drawing_layout_framed, Block, Frame, Layout};
use print_service::{api, fit, Settings};
use proptest::prelude::*;
use serde_json::json;

use crate::common::{cases, check, ok, post_json, seeds, virtually, Verdict};
use crate::fake::World;
use crate::jobs::{has, items, of_version_2, profile, stand_in, Sheet};
use crate::paper::{read, Token};

/// A job on a fresh printer, twice: the answer and the bytes of each.
async fn print(items: &[Item], profile: &Profile) -> Vec<(u16, JobAnswer, Option<Vec<u8>>)> {
    let world = World::new();
    let reg = Registry::start_on(&Settings::default(), world.systems());
    let app = api::router(reg);
    let mut done = Vec::new();
    for n in 0..2 {
        let body = json!({
            "schema_version": 2,
            "printer": {
                "connection": {"kind": "tcp", "address": "192.0.2.10:9100"},
                "profile": profile,
            },
            "mode": "wait",
            "job_id": format!("order-{n}"),
            "items": items,
        });
        let before = world.attempts().len();
        let (code, answer) = post_json(&app, "/v2/print", &body).await;
        let answer = serde_json::from_value(answer).unwrap();
        let bytes = world.attempts().into_iter().nth(before).map(|a| a.bytes);
        done.push((code, answer, bytes));
    }
    done
}

/// Why a job must be refused, by the contract: the first item with something wrong, the reason, the
/// character.
fn refusal(
    items: &[Item],
    has_qr: bool,
    prints: impl Fn(char) -> bool,
) -> Option<(usize, &'static str, Option<char>)> {
    items.iter().enumerate().find_map(|(index, item)| {
        let unprintable = |text: &str| {
            let c = text.chars().find(|c| !prints(*c))?;
            Some((index, reason::CHAR_NOT_IN_CODE_PAGE, Some(c)))
        };
        let bad = |code| Some((index, code, None));
        match item {
            Item::Text { text, .. } => unprintable(&text.replace('\n', "")),
            Item::Pair { left, right, .. } => unprintable(left).or_else(|| unprintable(right)),
            Item::Rule { ch } if ch.chars().count() != 1 => bad(reason::BAD_ITEM),
            Item::Rule { ch } => unprintable(ch),
            Item::Qr { .. } if !has_qr => bad(reason::QR_NOT_SUPPORTED),
            Item::Qr { data, size } => {
                let wrong_size = size.is_some_and(|s| !(1..=16).contains(&s));
                let wrong = wrong_size || !(1..=2331).contains(&data.len());
                wrong.then_some((index, reason::BAD_ITEM, None))
            }
            Item::Feed { .. } | Item::Cut {} | Item::Drawer {} => None,
        }
    })
}

/// What was replaced: how many, and the first ones.
#[derive(Default)]
struct Replaced {
    count: usize,
    named: Vec<String>,
}

impl Replaced {
    /// `text` as it must be on paper.
    fn text(&mut self, text: &str, prints: &dyn Fn(char) -> bool) -> String {
        let mut out = String::new();
        for c in text.chars() {
            if prints(c) || c.is_control() {
                out.push(c);
                continue;
            }
            self.count += 1;
            let c_named = c.to_string();
            if self.named.len() < 8 && !self.named.contains(&c_named) {
                self.named.push(c_named);
            }
            out.push_str(stand_in(c, prints));
        }
        out
    }

    /// The same for all the texts of a job.
    fn items(&mut self, items: &[Item], prints: &dyn Fn(char) -> bool) -> Vec<Item> {
        let mut done = items.to_vec();
        for item in &mut done {
            match item {
                Item::Text { text, .. } | Item::Rule { ch: text } => {
                    *text = self.text(text, prints);
                }
                Item::Pair { left, right, .. } => {
                    *left = self.text(left, prints);
                    *right = self.text(right, prints);
                }
                _ => {}
            }
        }
        done
    }
}

fn len(s: &str) -> usize {
    s.chars().count()
}

fn words(s: &str) -> VecDeque<String> {
    let words = s.split(' ').filter(|w| !w.is_empty());
    words.map(String::from).collect()
}

/// That `lines` hold the words of `text` in their order and nothing else, a word in one piece unless
/// it is longer than `cut_over`: then every piece but the last ends its line.
fn holds_words(lines: &[String], text: &str, cut_over: usize) -> Verdict {
    let wrong = |why: &str| format!("{why}: {text:?} came out as {lines:?}");
    let mut left = words(text);
    for line in lines {
        let mut pieces = words(line);
        while let Some(piece) = pieces.pop_front() {
            let word = left.pop_front().ok_or_else(|| wrong("too many words"))?;
            let rest = word.strip_prefix(piece.as_str());
            let rest = rest.ok_or_else(|| wrong("a word lost or changed"))?;
            if !rest.is_empty() {
                ok(len(&word) > cut_over && pieces.is_empty(), || {
                    wrong("a word cut")
                })?;
                left.push_front(rest.to_string());
            }
        }
    }
    ok(left.is_empty(), || wrong("words are missing"))
}

/// The lines of a `text` item (R2, R3).
fn text_is(lines: &[String], text: &str, width: usize) -> Verdict {
    let mut rest = lines;
    for paragraph in text.split('\n') {
        // One that fits is printed as it is, its spaces too.
        let n = if len(paragraph) <= width {
            ok(rest.first().is_some_and(|l| l == paragraph), || {
                format!("{paragraph:?} is not a line of its own: {rest:?}")
            })?;
            1
        } else {
            let taken = |n: &usize| holds_words(&rest[..*n], paragraph, width).is_ok();
            let n = (1..=rest.len()).find(taken);
            n.ok_or_else(|| format!("{paragraph:?} came out as {rest:?}"))?
        };
        rest = &rest[n..];
    }
    ok(rest.is_empty(), || {
        format!("lines nobody asked for: {rest:?}")
    })
}

/// The lines of a `pair` item (R4): the right part whole at the right edge, whatever the left one.
fn pair_is(lines: &[String], left: &str, right: &str, width: usize) -> Verdict {
    let wrong = |why: &str| format!("{why}: {left:?} and {right:?} came out as {lines:?}");
    let (last, before) = lines.split_last().ok_or_else(|| wrong("nothing"))?;
    if right.is_empty() {
        text_is(lines, left, width)
    } else if len(right) > width {
        // It takes lines of its own.
        ok(len(last) == width, || wrong("not at the right edge"))?;
        holds_words(lines, &format!("{left} {right}"), width)
    } else {
        ok(len(last) == width, || wrong("not at the right edge"))?;
        let beside = last.strip_suffix(right);
        let beside = beside.ok_or_else(|| wrong("the right part is not whole"))?;
        ok(words(beside).is_empty() || beside.ends_with(' '), || {
            wrong("no space between the parts")
        })?;
        // Beside the right part a word has less room.
        let room = if words(beside).is_empty() {
            width
        } else {
            width.saturating_sub(len(right) + 1)
        };
        let mut lefts = before.to_vec();
        lefts.push(beside.to_string());
        holds_words(&lefts, left, room)
    }
}

fn mode(bold: bool, size: Size) -> u8 {
    let bits = match size {
        Size::Normal => 0,
        Size::DoubleHeight => 0x10,
        Size::DoubleWidth => 0x20,
        Size::Double => 0x30,
    };
    bits + if bold { 8 } else { 0 }
}

/// The tokens of a job, taken one after another.
struct Reel(VecDeque<Token>);

impl Reel {
    fn expect(&mut self, want: Token) -> Verdict {
        let got = self.0.pop_front();
        ok(got.as_ref() == Some(&want), || {
            format!("{got:?} instead of {want:?}")
        })
    }

    fn lines(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        while let Some(Token::Line(line)) = self.0.front() {
            lines.push(line.clone());
            self.0.pop_front();
        }
        lines
    }

    /// The cut the printer has, or that it was skipped.
    fn cut(&mut self, kind: Cut, index: usize, skipped: &mut Vec<(usize, String)>) -> Verdict {
        match kind {
            Cut::None => {
                skipped.push((index, "cut".into()));
                Ok(())
            }
            Cut::Partial => self.expect(Token::Cut(0x42)),
            Cut::Full => self.expect(Token::Cut(0x41)),
        }
    }
}

/// R1 to R7 for a job that was printed.
fn paper_is(items: &[Item], sheet: &Sheet, answer: &JobAnswer, bytes: &[u8]) -> Verdict {
    let prints = |c| has(sheet.page, c);
    let mut replaced = Replaced::default();
    let mut on_paper = |text: &str| {
        if sheet.substitutes {
            replaced.text(text, &prints)
        } else {
            text.to_string()
        }
    };
    let mut skipped = Vec::new();
    let mut reel = Reel(read(bytes, sheet.page)?.into());
    reel.expect(Token::Init)?;
    reel.expect(Token::CodePage(sheet.number))?;
    if sheet.feed_before > 0 {
        reel.expect(Token::Feed(sheet.feed_before))?;
    }
    let mut most = 64;
    for (index, item) in items.iter().enumerate() {
        let here = |e: String| format!("item {index}: {e}");
        most += 64 + 3 * sheet.width;
        match item {
            Item::Text {
                text,
                align,
                bold,
                size,
            } => {
                let n = match align {
                    Align::Left => 0,
                    Align::Center => 1,
                    Align::Right => 2,
                };
                reel.expect(Token::Align(n)).map_err(here)?;
                reel.expect(Token::Mode(mode(*bold, *size))).map_err(here)?;
                let wide = matches!(size, Size::DoubleWidth | Size::Double);
                let width = if wide { sheet.width / 2 } else { sheet.width };
                let lines = reel.lines();
                ok(lines.iter().all(|l| len(l) <= width), || {
                    here(format!("wider than {width}: {lines:?}"))
                })?;
                let text = on_paper(text);
                most += 8 * len(&text);
                text_is(&lines, &text, width).map_err(here)?;
            }
            Item::Pair { left, right, bold } => {
                reel.expect(Token::Align(0)).map_err(here)?;
                reel.expect(Token::Mode(mode(*bold, Size::Normal)))
                    .map_err(here)?;
                let lines = reel.lines();
                ok(lines.iter().all(|l| len(l) <= sheet.width), || {
                    here(format!("wider than {}: {lines:?}", sheet.width))
                })?;
                let (left, right) = (on_paper(left), on_paper(right));
                most += 8 * (len(&left) + len(&right));
                pair_is(&lines, &left, &right, sheet.width).map_err(here)?;
            }
            Item::Rule { ch } => {
                reel.expect(Token::Align(0)).map_err(here)?;
                reel.expect(Token::Mode(0)).map_err(here)?;
                let line = on_paper(ch).chars().cycle().take(sheet.width).collect();
                reel.expect(Token::Line(line)).map_err(here)?;
            }
            Item::Qr { data, size } => {
                most += data.len();
                reel.expect(Token::Align(1)).map_err(here)?;
                let want = Token::Qr {
                    size: size.unwrap_or(sheet.qr_size),
                    data: data.clone().into_bytes(),
                };
                reel.expect(want).map_err(here)?;
                reel.expect(Token::Align(0)).map_err(here)?;
            }
            Item::Feed { lines } => reel.expect(Token::Feed(*lines)).map_err(here)?,
            Item::Cut {} => reel.cut(sheet.cut, index, &mut skipped).map_err(here)?,
            Item::Drawer {} if sheet.drawer => reel.expect(Token::Drawer).map_err(here)?,
            Item::Drawer {} => skipped.push((index, "drawer".into())),
        }
    }
    if sheet.feed_after > 0 {
        reel.expect(Token::Feed(sheet.feed_after))?;
    }
    if sheet.cut_after {
        reel.cut(sheet.cut, items.len(), &mut skipped)?;
    }
    ok(reel.0.is_empty(), || {
        format!("more than the job: {:?}", reel.0)
    })?;
    ok(bytes.len() <= most, || {
        format!("{} bytes, {most} at most", bytes.len())
    })?;

    let told: Vec<_> = answer
        .skipped
        .iter()
        .map(|s| (s.index, s.kind.clone()))
        .collect();
    ok(told == skipped, || {
        format!("skipped {skipped:?}, the answer says {told:?}")
    })?;
    let told = answer.substituted.clone();
    let told = told.map(|s| (s.count, s.characters));
    let named = replaced.named.join(" ");
    let true_words = (replaced.count > 0).then_some((replaced.count, named));
    ok(told == true_words, || {
        format!("replaced {true_words:?}, the answer says {told:?}")
    })
}

#[test]
fn the_paper_holds_the_job_and_nothing_else() {
    let cases = (items(), profile());
    check(seeds!("receipt"), cases, |(items, profile)| {
        let done = virtually(print(items, profile));
        ok(done[0].2 == done[1].2, || {
            "the same job came out in two ways".to_string()
        })?;
        let (code, answer, bytes) = &done[0];
        let sheet = Sheet::from(profile);
        // Replacing leaves only the control characters to refuse.
        let prints = |c: char| {
            let replaced = sheet.substitutes && !c.is_control();
            has(sheet.page, c) || replaced
        };
        match (refusal(items, sheet.has_qr, prints), bytes) {
            (Some(want), None) => {
                let character = answer.character.as_ref().and_then(|c| c.chars().next());
                let index = answer.item_index.unwrap_or(usize::MAX);
                let code_told = answer.reason_code.as_deref().unwrap_or("");
                let got = (index, code_told, character);
                let refused = answer.outcome == Outcome::Refused && *code == 400;
                ok(refused && got == want, || {
                    format!("{got:?} instead of {want:?}: {answer:?}")
                })
            }
            (Some(want), Some(_)) => Err(format!("printed in spite of {want:?}")),
            (None, None) => Err(format!("not printed: {answer:?}")),
            (None, Some(bytes)) => {
                ok(answer.outcome == Outcome::Printed && *code == 200, || {
                    format!("printed, and yet {answer:?}")
                })?;
                paper_is(items, &sheet, answer, bytes)
            }
        }
    });
}

/// Letters and the bytes they are on a page, the first one's; the next ones follow it. Written down
/// from the pages' own tables (IBM 866, RST 2018-91, Windows-1251), not taken from the service.
type Row = (&'static str, u8);

const ASCII: &[Row] = &[
    ("0123456789", 0x30),
    ("ABCDEFGHIJKLMNOPQRSTUVWXYZ", 0x41),
    ("abcdefghijklmnopqrstuvwxyz", 0x61),
    (" !\"#$%&'()*+,-./", 0x20),
];

/// The two DOS pages have these at the same places.
const DOS: &[Row] = &[
    ("АБВГДЕЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯ", 0x80),
    ("абвгдежзийклмноп", 0xA0),
    ("рстуфхцчшщъыьэюя", 0xE0),
    ("Ёё", 0xF0),
    ("№¤", 0xFC),
    ("\u{A0}", 0xFF),
];

const CP866: &[Row] = &[("ЄєЇї", 0xF2), ("°", 0xF8)];

const CP1125: &[Row] = &[("ҐґЄєІіЇї", 0xF2)];

const CP1251: &[Row] = &[
    ("АБВГДЕЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯ", 0xC0),
    ("абвгдежзийклмнопрстуфхцчшщъыьэюя", 0xE0),
    ("Ё", 0xA8),
    ("ё", 0xB8),
    ("Є", 0xAA),
    ("є", 0xBA),
    ("Ї", 0xAF),
    ("ї", 0xBF),
    ("Іі", 0xB2),
    ("Ґ", 0xA5),
    ("ґ", 0xB4),
    ("€", 0x88),
    ("¤", 0xA4),
    ("№", 0xB9),
    ("«", 0xAB),
    ("»", 0xBB),
    ("„…", 0x84),
    ("‘’“”", 0x91),
    ("–—", 0x96),
    ("\u{A0}", 0xA0),
    ("°", 0xB0),
];

/// Every one of them is sent as its byte, and one the page lacks is refused.
#[test]
fn the_letters_of_a_receipt_have_the_bytes_of_the_page() {
    let pages: [(&str, &[&[Row]], &str); 3] = [
        ("cp866", &[ASCII, DOS, CP866], "ІіҐґ«»„“”‘’–—…€₴"),
        ("cp1125", &[ASCII, DOS, CP1125], "«»„“”‘’–—…€₴°"),
        ("cp1251", &[ASCII, CP1251], "₴"),
    ];
    let text = |text: &str| Item::Text {
        text: text.into(),
        align: Align::Left,
        bold: false,
        size: Size::Normal,
    };
    for (page, rows, lacking) in pages {
        let profile = Profile {
            code_page: Some(page.into()),
            unencodable: Some(Unencodable::Refuse),
            ..Profile::of(Base::Mm80)
        };
        for (letters, first) in rows.iter().copied().flatten() {
            let (code, answer, bytes) = virtually(print(&[text(letters)], &profile)).remove(0);
            assert_eq!(code, 200, "{page} {letters}: {answer:?}");
            let mut want: Vec<u8> = (*first..=0xFF).take(len(letters)).collect();
            want.push(0x0A);
            let bytes = bytes.unwrap();
            let there = bytes.windows(want.len()).any(|w| w == want);
            assert!(there, "{page} {letters}: {bytes:02X?}");
        }
        for c in lacking.chars() {
            let (code, answer, _) =
                virtually(print(&[text(&c.to_string())], &profile)).remove(0);
            assert_eq!(code, 400, "{page} {c}: {answer:?}");
            assert_eq!(answer.character, Some(c.to_string()), "{page}");
        }
    }
}

/// Every one of them in every job, whatever the profile: one that got through would be a command.
#[test]
fn no_control_character_reaches_a_printer() {
    let cases = ("[a-z ]{0,40}", "[a-z ]{0,40}", 0..4usize, profile());
    check(seeds!("control"), cases, |(a, b, place, profile)| {
        let caps = Capabilities::for_driver(profile.base, profile.chars_per_line)?;
        let controls = (0..0xA0u8).map(char::from).filter(|c| c.is_control());
        // A line feed ends a line of a text, and nothing else.
        for c in controls.filter(|c| *place > 0 || *c != '\n') {
            let text = format!("{a}{c}{b}");
            let item = match place {
                0 => Item::Text {
                    text,
                    align: Align::Left,
                    bold: false,
                    size: Size::Normal,
                },
                1 => Item::Pair {
                    left: text,
                    right: b.clone(),
                    bold: false,
                },
                2 => Item::Pair {
                    left: b.clone(),
                    right: text,
                    bold: false,
                },
                _ => Item::Rule { ch: c.to_string() },
            };
            let items = [item];
            let (code, answer, bytes) = virtually(print(&items, profile)).remove(0);
            let named = answer.character == Some(c.to_string());
            ok(code == 400 && named && bytes.is_none(), || {
                format!("{c:?}: {code} {answer:?}, the printer got {bytes:?}")
            })?;
            let drawn = drawing_layout_framed(&of_version_2(&items), &caps, &Frame::default());
            ok(drawn.is_err_and(|r| r.character == Some(c)), || {
                format!("{c:?} is drawn")
            })?;
        }
        Ok(())
    });
}

// ── R8: the page of a Windows driver ─────────────────────────────────────────

fn page() -> impl Strategy<Value = PageInfo> {
    let dpi = || prop_oneof![Just(180u32), Just(203), Just(300), Just(600), 72..1200u32];
    let height = prop_oneof![Just(0u32), 40..600u32, 600..20_000u32];
    (
        100..6000u32,
        height,
        dpi(),
        dpi(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(printable_w, printable_h, dpi_x, dpi_y, square, custom_length)| PageInfo {
                printable_w,
                printable_h,
                dpi_x,
                dpi_y: if square { dpi_x } else { dpi_y },
                custom_length,
            },
        )
}

/// Every mark is within the grid and the page, below or beside what came before it, and the texts
/// are the layout's lines in their order.
fn drawn_is(p: &Plan, page: &PageInfo, lines: &[String]) -> Verdict {
    let m = p.metrics;
    ok(m.grid_x + m.grid_w <= page.printable_w, || {
        format!("the grid is wider than the page: {m:?}")
    })?;
    let mut texts = Vec::new();
    let mut breaks = 0;
    let mut top = 0;
    for cmd in &p.cmds {
        let (x, y, w, h) = match cmd {
            Cmd::PageBreak => {
                breaks += 1;
                top = 0;
                continue;
            }
            Cmd::Rect { x, y, w, h } => (*x, *y, *w, *h),
            Cmd::Text {
                x,
                y,
                cell_w,
                cell_h,
                text,
                ..
            } => {
                texts.push(text.clone());
                (*x, *y, len(text) as u32 * cell_w, *cell_h)
            }
        };
        let inside = x >= m.grid_x && x + w <= m.grid_x + m.grid_w;
        let on_page = page.custom_length || y + h <= page.printable_h;
        ok(inside && on_page && y >= top && w > 0 && h > 0, || {
            format!("{cmd:?} is not on the page of {page:?} with the grid {m:?}")
        })?;
        top = y;
    }
    ok(texts == lines, || {
        format!("drawn {texts:?} instead of {lines:?}")
    })?;
    ok(p.pages == breaks + 1, || {
        format!("{} pages, {breaks} breaks", p.pages)
    })?;
    ok(breaks == 0 || !page.custom_length, || {
        "a break on a page as long as the job".to_string()
    })
}

/// The texts the plan must have: the job's lines in their order.
fn lines_of(items: &[Item], layout: &Layout, width: usize) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let here = |e: String| format!("item {index}: {e}");
        let own = layout.blocks.iter().find_map(|b| match b {
            Block::Lines {
                index: i, lines, ..
            } if *i == index => Some(lines.clone()),
            _ => None,
        });
        let own = own.unwrap_or_default();
        match item {
            Item::Text { text, size, .. } => {
                let wide = matches!(size, Size::DoubleWidth | Size::Double);
                let width = if wide { width / 2 } else { width };
                ok(own.iter().all(|l| len(l) <= width), || {
                    here(format!("wider than {width}: {own:?}"))
                })?;
                text_is(&own, text, width).map_err(here)?;
            }
            Item::Pair { left, right, .. } => pair_is(&own, left, right, width).map_err(here)?,
            // These two are drawn as lines.
            Item::Rule { ch } if !["-", "="].contains(&ch.as_str()) => lines.push(ch.repeat(width)),
            _ => {}
        }
        // A line of spaces is nothing to draw.
        lines.extend(own.into_iter().filter(|l| l.chars().any(|c| c != ' ')));
    }
    Ok(lines)
}

/// The job on `page`; one it does not fit is refused for a reason there is.
fn planned(items: &[Item], layout: &Layout, page: &PageInfo, grid: &Grid) -> Verdict {
    let lines = lines_of(items, layout, usize::from(grid.chars_per_line))?;
    match plan(layout, page, grid) {
        Ok(p) => drawn_is(&p, page, &lines),
        Err(PlanError::Page(e)) => {
            let margins = [grid.margin_left, grid.margin_right].map(|m| mm10_to_px(m, page.dpi_x));
            let least = u32::from(grid.chars_per_line) * MIN_CELL + margins[0] + margins[1];
            let narrow = page.printable_w < least || page.dpi_y * 2 < page.dpi_x;
            // On a page of its own length a line may be higher than the page.
            ok(narrow || !page.custom_length, || {
                format!("the page is wide enough, and yet: {e}")
            })
        }
        Err(PlanError::Item(r)) => {
            let index = r.item_index.unwrap_or(usize::MAX);
            ok(matches!(items.get(index), Some(Item::Qr { .. })), || {
                format!("not a QR code: {r:?}")
            })
        }
    }
}

#[test]
fn the_drivers_page_holds_every_line_of_the_job() {
    let margin = || prop_oneof![2 => Just(0u16), 1 => 0..=100u16];
    let jobs = (items(), profile(), page(), margin(), margin());
    let with_replaced = Cell::new(0);
    check(seeds!("drawing"), jobs, |case| {
        let (items, profile, page, left, right) = case;
        let sheet = Sheet::from(profile);
        let caps = Capabilities::for_driver(profile.base, profile.chars_per_line)?;
        let frame = Frame {
            feed_before: sheet.feed_before,
            feed_after: sheet.feed_after,
            cut_after: false,
            beep: false,
        };
        // A driver draws the letters of any code page, but no character beyond U+FFFF.
        let drawn = |c: char| !c.is_control() && u32::from(c) <= 0xFFFF;
        let prints = |c: char| drawn(c) || (sheet.substitutes && !c.is_control());
        let want = refusal(items, true, prints);
        let unencodable = profile.unencodable.unwrap_or_default();
        let laid_out = fit::ready(&of_version_2(items), &caps, &frame, unencodable, true);
        match (laid_out, want) {
            (Ok(ready), None) => {
                let layout = ready.layout;
                let mut replaced = Replaced::default();
                let items = &replaced.items(items, &drawn);
                let told = ready.notes.substituted;
                ok(told.count == replaced.count, || {
                    format!("{} replaced, told {told:?}", replaced.count)
                })?;
                with_replaced.set(with_replaced.get() + u32::from(replaced.count > 0));
                let grid = Grid {
                    chars_per_line: caps.chars_per_line,
                    margin_left: *left,
                    margin_right: *right,
                };
                let long = PageInfo {
                    custom_length: true,
                    ..*page
                };
                planned(items, &layout, &long, &grid)?;
                planned(items, &layout, page, &grid)
            }
            (Err(r), Some((index, code, c))) => {
                let same = (r.item_index, r.code, r.character) == (Some(index), code, c);
                ok(same, || format!("refused {r:?} instead of {want:?}"))
            }
            (got, want) => Err(format!("{got:?} instead of {want:?}")),
        }
    });
    let with_replaced = with_replaced.get();
    println!("a character was replaced in {with_replaced} drawn jobs");
    assert!(cases() < 64 || with_replaced * 32 >= cases(), "too rare");
}
