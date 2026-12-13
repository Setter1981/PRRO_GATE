//! The output: typed print items, and their fixed-width text rendering.
//!
//! Text rendering rules (spec 5.1): `Text` → padded line(s); `Separator` → `-` × width;
//! `Qr`, `Feed`, `Cut` → no line. Width is counted in characters (`char`s), so
//! Ukrainian letters and `’` count as one. Long text wraps at spaces; a single token longer
//! than the width is cut into width-long pieces. Every rendered line is exactly `width`
//! characters long.

use serde::{Deserialize, Serialize};

use crate::model::{LocalDate, LocalDateTime};

/// How a text item is placed on its line(s).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Align {
    Left,
    Center,
    Right,
    /// `left` flush left, `right` flush right on the same line when both fit; otherwise
    /// `left` wraps and `right` lands right-aligned on the last line (or its own line).
    Split,
}

/// One typed print item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum PrintItem {
    /// A text line. `right` is used only with [`Align::Split`]. `bold` / `wide` are emphasis
    /// hints for a consumer that can print them; the text renderer ignores them.
    Text {
        left: String,
        right: Option<String>,
        align: Align,
        bold: bool,
        wide: bool,
    },
    /// A full-width row of `-`.
    Separator,
    /// The QR code; `content` is the check link.
    Qr { content: String },
    /// Paper feed before a cut.
    Feed { lines: u8 },
    /// Paper cut.
    Cut,
}

impl PrintItem {
    pub(crate) fn left(text: impl Into<String>) -> Self {
        Self::text(text, None, Align::Left, false)
    }
    pub(crate) fn center(text: impl Into<String>) -> Self {
        Self::text(text, None, Align::Center, false)
    }
    pub(crate) fn center_bold(text: impl Into<String>) -> Self {
        Self::text(text, None, Align::Center, true)
    }
    pub(crate) fn right(text: impl Into<String>) -> Self {
        Self::text(text, None, Align::Right, false)
    }
    pub(crate) fn split(left: impl Into<String>, right: impl Into<String>) -> Self {
        Self::text(left, Some(right.into()), Align::Split, false)
    }
    pub(crate) fn split_bold(left: impl Into<String>, right: impl Into<String>) -> Self {
        Self::text(left, Some(right.into()), Align::Split, true)
    }
    fn text(left: impl Into<String>, right: Option<String>, align: Align, bold: bool) -> Self {
        PrintItem::Text {
            left: left.into(),
            right,
            align,
            bold,
            wide: false,
        }
    }
}

/// The number of characters per line — a per-register / per-call **setting**, not a property
/// of the paper (operator, 2026-12-12). The text is laid out for a monospaced font, so column
/// arithmetic is in characters.
///
/// Bounds: below [`Width::MIN`] (18, the incumbent's minimum `ExportLength`) a width is
/// **refused** by [`Width::new`]; a stored setting can instead be brought into range with
/// [`Width::clamped`], the way the incumbent treats `ExportLength`. [`Width::MAX`] is no paper
/// assumption, only a sanity ceiling that rejects a garbled value (e.g. `4000`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Width(u16);

impl Width {
    pub const MIN: u16 = 18;
    pub const MAX: u16 = 160;
    /// 58 mm paper (the incumbent calls it 57 mm): its 29 characters (Consolas 8 pt). A printer
    /// service with a 384-dot head and a 12-dot font would use 32 — any width can be passed.
    pub const PAPER_58: Width = Width(29);
    /// 80 mm paper: the incumbent's 40 characters (576-dot heads: 48).
    pub const PAPER_80: Width = Width(40);
    /// The incumbent's default `ExportLength` for the lines handed to 1C.
    pub const EXPORT_DEFAULT: Width = Width(30);

    /// `None` outside `MIN..=MAX` — the refusing constructor (a request parameter).
    pub const fn new(chars: u16) -> Option<Width> {
        if chars >= Self::MIN && chars <= Self::MAX {
            Some(Width(chars))
        } else {
            None
        }
    }

    /// Brought into `MIN..=MAX` — for a stored setting, as the incumbent clamps `ExportLength`.
    pub fn clamped(chars: u16) -> Width {
        Width(chars.clamp(Self::MIN, Self::MAX))
    }

    /// The width a register prints with: an explicit characters-per-line setting wins over
    /// the paper preset (operator, 2026-12-12); the setting is clamped like `ExportLength`.
    pub fn from_setting(paper: Paper, chars_per_line: Option<u16>) -> Width {
        chars_per_line.map_or(paper.width(), Width::clamped)
    }

    pub const fn chars(self) -> u16 {
        self.0
    }
}

/// Paper roll preset. Only a preset: the characters per line are a setting that overrides it
/// ([`Width::from_setting`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Paper {
    /// 58 mm (the incumbent's "57 mm"), 29 characters.
    Mm58,
    /// 80 mm, 40 characters.
    Mm80,
}

impl Paper {
    /// D1 (operator, 2026-12-12): a new register defaults to the narrow paper.
    pub const DEFAULT: Paper = Paper::Mm58;

    pub fn width(self) -> Width {
        match self {
            Paper::Mm58 => Width::PAPER_58,
            Paper::Mm80 => Width::PAPER_80,
        }
    }
}

/// Money from kopecks: two decimals, dot separator, no thousands separator, `-` for negative
/// (`12345` → `123.45`, `-5` → `-0.05`). Integer arithmetic only.
pub fn money(kop: i64) -> String {
    let sign = if kop < 0 { "-" } else { "" };
    let abs = kop.unsigned_abs();
    format!("{sign}{}.{:02}", abs / 100, abs % 100)
}

/// Quantity from thousandths: always three decimals (`1000` → `1.000`, `1500` → `1.500`).
pub fn quantity(milli: i64) -> String {
    let sign = if milli < 0 { "-" } else { "" };
    let abs = milli.unsigned_abs();
    format!("{sign}{}.{:03}", abs / 1000, abs % 1000)
}

/// `DD.MM.YYYY`
pub(crate) fn paper_date(d: &LocalDate) -> String {
    format!("{:02}.{:02}.{:04}", d.day, d.month, d.year)
}

/// `HH-MM-SS` — the incumbent's paper time (dashes, as the spec gives it).
pub(crate) fn paper_time(t: &LocalDateTime) -> String {
    format!("{:02}-{:02}-{:02}", t.hour, t.minute, t.second)
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

fn spaces(n: usize) -> String {
    " ".repeat(n)
}

/// Word-wrap `text` to `width` characters. Text that fits is returned as is (inner spacing
/// kept). Otherwise it breaks at spaces; a token longer than the width is cut into pieces.
/// Never returns an empty vector; every piece is at most `width` characters.
fn wrap(text: &str, width: usize) -> Vec<String> {
    if char_len(text) <= width {
        return vec![text.to_string()];
    }
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;
    for token in text.split(' ').filter(|t| !t.is_empty()) {
        let tlen = char_len(token);
        if tlen > width {
            // Hard-break the over-long token; its tail stays open for the next token.
            if cur_len > 0 {
                lines.push(std::mem::take(&mut cur));
            }
            let chars: Vec<char> = token.chars().collect();
            let mut pieces = chars.chunks(width).map(|c| c.iter().collect::<String>());
            let mut last = pieces.next().unwrap_or_default();
            for p in pieces {
                lines.push(std::mem::replace(&mut last, p));
            }
            cur_len = char_len(&last);
            cur = last;
        } else if cur_len == 0 {
            cur = token.to_string();
            cur_len = tlen;
        } else if cur_len + 1 + tlen <= width {
            cur.push(' ');
            cur.push_str(token);
            cur_len += 1 + tlen;
        } else {
            lines.push(std::mem::replace(&mut cur, token.to_string()));
            cur_len = tlen;
        }
    }
    if cur_len > 0 || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

fn pad_left_aligned(s: &str, width: usize) -> String {
    format!("{s}{}", spaces(width - char_len(s)))
}

fn pad_right_aligned(s: &str, width: usize) -> String {
    format!("{}{s}", spaces(width - char_len(s)))
}

fn pad_centered(s: &str, width: usize) -> String {
    let free = width - char_len(s);
    let before = free / 2;
    format!("{}{s}{}", spaces(before), spaces(free - before))
}

/// The text lines of one item at `width` (none for QR, feed and cut).
pub fn render_item(item: &PrintItem, width: Width) -> Vec<String> {
    let w = usize::from(width.chars());
    match item {
        PrintItem::Separator => vec!["-".repeat(w)],
        PrintItem::Qr { .. } | PrintItem::Feed { .. } | PrintItem::Cut => Vec::new(),
        PrintItem::Text {
            left, right, align, ..
        } => match align {
            Align::Left => wrap(left, w)
                .iter()
                .map(|l| pad_left_aligned(l, w))
                .collect(),
            Align::Center => wrap(left, w).iter().map(|l| pad_centered(l, w)).collect(),
            Align::Right => wrap(left, w)
                .iter()
                .map(|l| pad_right_aligned(l, w))
                .collect(),
            Align::Split => render_split(left, right.as_deref().unwrap_or(""), w),
        },
    }
}

fn render_split(left: &str, right: &str, w: usize) -> Vec<String> {
    let (ll, rl) = (char_len(left), char_len(right));
    if rl == 0 {
        return wrap(left, w)
            .iter()
            .map(|l| pad_left_aligned(l, w))
            .collect();
    }
    if ll == 0 {
        return wrap(right, w)
            .iter()
            .map(|l| pad_right_aligned(l, w))
            .collect();
    }
    if ll + 1 + rl <= w {
        return vec![format!("{left}{}{right}", spaces(w - ll - rl))];
    }
    let mut lefts = wrap(left, w);
    let last = lefts.pop().unwrap_or_default();
    let mut out: Vec<String> = lefts.iter().map(|l| pad_left_aligned(l, w)).collect();
    let last_len = char_len(&last);
    if last_len + 1 + rl <= w {
        out.push(format!("{last}{}{right}", spaces(w - last_len - rl)));
    } else {
        out.push(pad_left_aligned(&last, w));
        out.extend(wrap(right, w).iter().map(|r| pad_right_aligned(r, w)));
    }
    out
}

/// All text lines of `items` at `width`, in order. Every line is exactly `width` characters.
pub fn render_text(items: &[PrintItem], width: Width) -> Vec<String> {
    items.iter().flat_map(|i| render_item(i, width)).collect()
}

/// How many text lines precede the QR item at `width` — where a plain-text consumer puts the
/// QR. `None` when the items carry no QR.
pub fn qr_after_line(items: &[PrintItem], width: Width) -> Option<usize> {
    let pos = items
        .iter()
        .position(|i| matches!(i, PrintItem::Qr { .. }))?;
    Some(render_text(&items[..pos], width).len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(n: u16) -> Width {
        Width::new(n).expect("width in range")
    }

    #[test]
    fn money_formats_kopecks_with_two_decimals_and_a_dot() {
        assert_eq!(money(0), "0.00");
        assert_eq!(money(5), "0.05");
        assert_eq!(money(12345), "123.45");
        assert_eq!(money(100), "1.00");
        assert_eq!(money(123456789), "1234567.89");
        assert_eq!(money(-5), "-0.05");
        assert_eq!(money(-12345), "-123.45");
        assert_eq!(money(i64::MIN), "-92233720368547758.08");
    }

    #[test]
    fn quantity_always_has_three_decimals() {
        assert_eq!(quantity(1000), "1.000");
        assert_eq!(quantity(1), "0.001");
        assert_eq!(quantity(1500), "1.500");
        assert_eq!(quantity(12345), "12.345");
        assert_eq!(quantity(0), "0.000");
        assert_eq!(quantity(-2000), "-2.000");
    }

    #[test]
    fn width_refuses_below_18_and_above_the_sanity_ceiling() {
        assert_eq!(Width::new(17), None);
        assert_eq!(Width::new(18).map(Width::chars), Some(18));
        assert_eq!(Width::new(64).map(Width::chars), Some(64));
        assert_eq!(Width::new(160).map(Width::chars), Some(160));
        assert_eq!(Width::new(161), None);
        assert_eq!(Width::new(0), None);
        assert_eq!(Width::clamped(0).chars(), 18);
        assert_eq!(Width::clamped(17).chars(), 18);
        assert_eq!(Width::clamped(30).chars(), 30);
        assert_eq!(Width::clamped(4000).chars(), 160);
        assert_eq!(Paper::Mm58.width().chars(), 29);
        assert_eq!(Paper::Mm80.width().chars(), 40);
        assert_eq!(Paper::DEFAULT, Paper::Mm58);
        assert_eq!(Width::EXPORT_DEFAULT.chars(), 30);
    }

    #[test]
    fn characters_per_line_setting_overrides_the_paper_preset() {
        assert_eq!(Width::from_setting(Paper::Mm58, None).chars(), 29);
        assert_eq!(Width::from_setting(Paper::Mm80, None).chars(), 40);
        assert_eq!(Width::from_setting(Paper::Mm58, Some(32)).chars(), 32);
        assert_eq!(Width::from_setting(Paper::Mm80, Some(48)).chars(), 48);
        assert_eq!(Width::from_setting(Paper::Mm80, Some(5)).chars(), 18);
    }

    #[test]
    fn wrap_keeps_fitting_text_untouched() {
        assert_eq!(wrap("А  Б", 10), vec!["А  Б"]);
        assert_eq!(wrap("", 10), vec![""]);
        assert_eq!(wrap("0123456789", 10), vec!["0123456789"]);
    }

    #[test]
    fn wrap_breaks_at_spaces() {
        assert_eq!(
            wrap("Хліб житній нарізний свіжий", 12),
            vec!["Хліб житній", "нарізний", "свіжий"]
        );
    }

    #[test]
    fn wrap_hard_breaks_a_token_longer_than_the_width() {
        let token = "x".repeat(60);
        let lines = wrap(&format!("ab {token} cd"), 18);
        assert_eq!(
            lines,
            vec![
                "ab".to_string(),
                "x".repeat(18),
                "x".repeat(18),
                "x".repeat(18),
                "xxxxxx cd".to_string(),
            ]
        );
        assert!(lines.iter().all(|l| char_len(l) <= 18));
    }

    #[test]
    fn left_center_right_pad_to_exact_width() {
        let t = |a| render_item(&PrintItem::text("ЧЕК", None, a, false), w(18));
        assert_eq!(t(Align::Left), vec!["ЧЕК               "]);
        assert_eq!(t(Align::Right), vec!["               ЧЕК"]);
        // 15 free: 7 before, 8 after.
        assert_eq!(t(Align::Center), vec!["       ЧЕК        "]);
    }

    #[test]
    fn split_puts_right_flush_on_the_same_line_when_it_fits() {
        let lines = render_item(&PrintItem::split("СУМА", "126.00 грн"), w(20));
        assert_eq!(lines, vec!["СУМА      126.00 грн"]);
    }

    #[test]
    fn split_needs_at_least_one_space_between_left_and_right() {
        // 8 + 1 + 10 = 19 > 18: no room for the space, the right part moves down.
        let lines = render_item(&PrintItem::split("ЗАОКРУГЛ", "1234567890"), w(18));
        assert_eq!(lines, vec!["ЗАОКРУГЛ          ", "        1234567890"]);
        // 7 + 1 + 10 = 18: fits with exactly one space.
        let fits = render_item(&PrintItem::split("ЗАОКРУГ", "1234567890"), w(18));
        assert_eq!(fits, vec!["ЗАОКРУГ 1234567890"]);
    }

    #[test]
    fn split_wraps_left_and_lands_right_on_the_last_line() {
        let lines = render_item(
            &PrintItem::split("Набір цукерок шоколадних асорті", "250.00 А"),
            w(20),
        );
        assert_eq!(
            lines,
            vec![
                "Набір цукерок       ",
                "шоколадних асорті   ",
                // "асорті" line has 17 chars; 17 + 1 + 8 > 20 → right on its own line.
                "            250.00 А",
            ]
        );
        let lines = render_item(
            &PrintItem::split("Набір цукерок шоколад", "250.00 А"),
            w(20),
        );
        assert_eq!(lines, vec!["Набір цукерок       ", "шоколад     250.00 А"]);
    }

    #[test]
    fn split_with_empty_left_is_right_aligned_and_with_empty_right_is_left() {
        assert_eq!(
            render_item(&PrintItem::split("", "ЧЕК № 1"), w(18)),
            vec!["           ЧЕК № 1"]
        );
        assert_eq!(
            render_item(&PrintItem::split("ЧЕК", ""), w(18)),
            vec!["ЧЕК               "]
        );
    }

    #[test]
    fn separator_and_non_text_items() {
        assert_eq!(
            render_item(&PrintItem::Separator, w(18)),
            vec!["-".repeat(18)]
        );
        for item in [
            PrintItem::Qr {
                content: "x".into(),
            },
            PrintItem::Feed { lines: 3 },
            PrintItem::Cut,
        ] {
            assert!(render_item(&item, w(18)).is_empty());
        }
    }

    #[test]
    fn ukrainian_letters_and_apostrophe_count_as_one_character() {
        let lines = render_item(&PrintItem::center("м’ясо їжа ґанок є"), w(18));
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].chars().count(), 18);
    }

    #[test]
    fn qr_after_line_counts_the_text_lines_before_the_qr() {
        let items = vec![
            PrintItem::center("А"),
            PrintItem::Separator,
            PrintItem::left("x".repeat(40)),
            PrintItem::Qr {
                content: "link".into(),
            },
            PrintItem::right("онлайн"),
        ];
        assert_eq!(qr_after_line(&items, w(20)), Some(4));
        assert_eq!(qr_after_line(&items[..3], w(20)), None);
    }

    #[test]
    fn print_item_json_shape() {
        let json = serde_json::to_value(PrintItem::center("ТОВ")).expect("json");
        assert_eq!(
            json,
            serde_json::json!({"t":"text","left":"ТОВ","right":null,"align":"center","bold":false,"wide":false})
        );
        assert_eq!(
            serde_json::to_value(PrintItem::Separator).expect("json"),
            serde_json::json!({"t":"separator"})
        );
        assert_eq!(
            serde_json::to_value(PrintItem::Qr {
                content: "u".into()
            })
            .expect("json"),
            serde_json::json!({"t":"qr","content":"u"})
        );
        assert_eq!(
            serde_json::to_value(PrintItem::Feed { lines: 3 }).expect("json"),
            serde_json::json!({"t":"feed","lines":3})
        );
        assert_eq!(
            serde_json::to_value(PrintItem::Cut).expect("json"),
            serde_json::json!({"t":"cut"})
        );
    }
}
