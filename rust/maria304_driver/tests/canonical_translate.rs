//! `session::canonical` — Maria operations → the gateway's request.
//!
//! The requests are pinned as golden JSON files (`tests/golden/canonical/`). The gateway's own
//! test (`rust/prro/tests/ingress_dto_parity.rs`) reads the SAME files into its real request
//! types (`deny_unknown_fields` everywhere) and runs them through its converter, so the two
//! crates cannot drift apart without one of the two tests turning red. The frames are written
//! here field by field from the layout tables of `session::receipt`, as `tests/receipt_parse.rs`
//! does — no recorded receipt exists yet.

use std::collections::BTreeMap;

use maria304_driver::bridge::dto::{CanonicalCommand, Discount, DiscountDirection};
use maria304_driver::bridge::RawFrame;
use maria304_driver::session::canonical::{
    command, opcode_class, receipt, receipt_rounded, CashRounding, Envelope, Maps, Mirrored,
    OpcodeClass, PaymentTarget, RefusalReason, Translation,
};
use maria304_driver::session::opcodes::{self, Class};
use serde_json::Value;

const FN: &str = "3001234567";
const CASHIER: &str = "csh-007";

fn key(frame: u32) -> String {
    format!("m304mirror:frames-20261216.jsonl:7:{frame}")
}

fn envelope(key: &str) -> Envelope<'_> {
    Envelope {
        fiscal_number: FN,
        cashier_id: CASHIER,
        idempotency_key: key,
    }
}

/// Tax letters `А` → group 1, `АГ` (VAT + excise) → group 4; payment form 0 → cash, 1 → the
/// first non-cash form.
fn maps() -> Maps {
    Maps {
        tax: BTreeMap::from([("А".to_string(), 1), ("АГ".to_string(), 4)]),
        payment: BTreeMap::from([(0, PaymentTarget::Cash), (1, PaymentTarget::Cashless1)]),
    }
}

/// The request equals the golden file, compared as JSON values. On a difference every line of
/// both is printed, `-` the golden and `+` what was built.
fn assert_golden(name: &str, golden: &str, command: &CanonicalCommand) {
    let want: Value = serde_json::from_str(golden)
        .unwrap_or_else(|e| panic!("{name}: the golden file is not JSON: {e}"));
    let got = serde_json::to_value(command).expect("a request serialises");
    if got != want {
        let want = serde_json::to_string_pretty(&want).unwrap_or_default();
        let got = serde_json::to_string_pretty(&got).unwrap_or_default();
        let diff: String = want
            .lines()
            .map(|line| format!("- {line}\n"))
            .chain(got.lines().map(|line| format!("+ {line}\n")))
            .collect();
        panic!("{name}: the request differs from the golden file\n{diff}");
    }
    let text = serde_json::to_string(command).expect("a request serialises");
    assert!(!text.contains("raw_frames"), "{name}: raw_frames sent");
}

// ── Frames, from the layout tables ──────────────────────────────────────

fn raw(opcode: &str, body: impl Into<String>) -> RawFrame {
    RawFrame {
        opcode: opcode.to_string(),
        body: body.into(),
    }
}

fn chars(text: &str) -> usize {
    text.chars().count()
}

/// `text` padded with spaces on the right to `width` characters.
fn pad(text: &str, width: usize) -> String {
    assert!(chars(text) <= width, "{text:?} is wider than {width}");
    format!("{text}{}", " ".repeat(width - chars(text)))
}

/// `value` as exactly `width` decimal digits.
fn num(value: u64, width: usize) -> String {
    let digits = value.to_string();
    assert!(digits.len() <= width, "{value} is wider than {width}");
    format!("{}{digits}", "0".repeat(width - digits.len()))
}

/// Two digits of length, then the text.
fn prefixed(text: &str) -> String {
    format!("{:02}{text}", chars(text))
}

/// The line's own discount / markup: kind `-` / `+`, name, amount.
type Adjustment = Option<(char, &'static str, u64)>;

fn line_adjustment(adjustment: Adjustment) -> String {
    match adjustment {
        None => format!("0{}{}", pad("", 13), num(0, 9)),
        Some((kind, name, amount)) => format!("{kind}{}{}", pad(name, 13), num(amount, 9)),
    }
}

#[derive(Clone, Copy)]
struct LineSpec {
    name: &'static str,
    sum: u64,
    price: u64,
    quantity: u64,
    divisible: bool,
    article: u64,
    adjustment: Adjustment,
}

fn flag(divisible: bool) -> char {
    if divisible {
        '0'
    } else {
        '1'
    }
}

/// `FICD` / `BFCD`: head 24, sum 9, price 9, quantity 6, flag, `0`, two tax letters (`0` =
/// none), article 9, discount kind + name 13 + amount 9, tail.
fn mode2(line: &LineSpec, letters: &str) -> String {
    let head: String = line.name.chars().take(24).collect();
    let tail: String = line.name.chars().skip(24).collect();
    format!(
        "{}{}{}{}{}0{letters}{}{}{tail}",
        pad(&head, 24),
        num(line.sum, 9),
        num(line.price, 9),
        num(line.quantity, 6),
        flag(line.divisible),
        num(line.article, 9),
        line_adjustment(line.adjustment)
    )
}

/// `FISC` / `BFIS`: head 12, sum 9, price 9, quantity 5, flag, `0`, eight tax slots of 6,
/// article (thousands as one of `0-9A-Z`, then 3 digits), discount, tail.
fn mode0(line: &LineSpec, slots: &[&str; 8]) -> String {
    let head: String = line.name.chars().take(12).collect();
    let tail: String = line.name.chars().skip(12).collect();
    let thousands = u32::try_from(line.article / 1000).expect("small article");
    let article = format!(
        "{}{}",
        char::from_digit(thousands, 36)
            .expect("a base-36 digit")
            .to_ascii_uppercase(),
        num(line.article % 1000, 3)
    );
    format!(
        "{}{}{}{}{}0{}{article}{}{tail}",
        pad(&head, 12),
        num(line.sum, 9),
        num(line.price, 9),
        num(line.quantity, 5),
        flag(line.divisible),
        slots.concat(),
        line_adjustment(line.adjustment)
    )
}

/// `COMP`: sale 10, return 10, forms 3, 2, 1, 0 at 10 each, then the RRN.
fn comp(sale: u64, returns: u64, forms: [u64; 4], rrn: &str) -> String {
    format!(
        "{}{}{}{}{}{}{rrn}",
        num(sale, 10),
        num(returns, 10),
        num(forms[3], 10),
        num(forms[2], 10),
        num(forms[1], 10),
        num(forms[0], 10)
    )
}

/// A receipt adjustment: amount 9, two tax letters (`0` = none), description.
fn receipt_adjustment(amount: u64, letters: &str, description: &str) -> String {
    format!("{}{letters}{description}", num(amount, 9))
}

/// `PSDt`: number, form 2, seven length-prefixed fields, fee 10, two signature digits.
fn slip(form: u64) -> String {
    [
        num(1, 1),
        num(form, 2),
        prefixed("M001"),
        prefixed("T0001"),
        prefixed("SALE"),
        prefixed("****1111"),
        prefixed("A1B2C3"),
        prefixed("VISA"),
        prefixed("RRN000123"),
        num(0, 10),
        "1".to_string(),
        "0".to_string(),
    ]
    .concat()
}

const NO_SLOT: &str = "000000";
const SLOTS_A: [&str; 8] = [
    "А02000", NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT,
];

/// 2 × 42.50 with a 5.00 discount, VAT + excise, two excise stamps and a barcode.
const BEER: LineSpec = LineSpec {
    name: "2203001000#Пиво світле 0.5",
    sum: 8500,
    price: 4250,
    quantity: 2,
    divisible: false,
    article: 101,
    adjustment: Some(('-', "Акція", 500)),
};

/// 1.234 kg × 25.99 = 32.07 (rounded), article mode 0.
const BREAD: LineSpec = LineSpec {
    name: "Хліб",
    sum: 3207,
    price: 2599,
    quantity: 1234,
    divisible: true,
    article: 7,
    adjustment: None,
};

/// A sale: 80.00 + 32.07 − 2.07 receipt discount = 110.00, paid 70.00 cash (10.00 change)
/// and 50.00 by card with its slip.
fn sale_frames() -> Vec<RawFrame> {
    vec![
        raw("PREP", "1"),
        raw(
            "ACLD",
            format!("{}{}", prefixed("ABCD123456"), prefixed("ABCD123457")),
        ),
        raw("TGCD", "4820000000017"),
        raw("FICD", mode2(&BEER, "АГ")),
        raw("FISC", mode0(&BREAD, &SLOTS_A)),
        raw("mDIS", receipt_adjustment(207, "00", "Знижка")),
        raw("PSDt", slip(1)),
        raw("COMP", comp(11_000, 0, [7000, 5000, 0, 0], "")),
    ]
}

const RYE: LineSpec = LineSpec {
    name: "Хліб житній",
    sum: 2500,
    price: 2500,
    quantity: 1,
    divisible: false,
    article: 7,
    adjustment: None,
};

fn return_frames() -> Vec<RawFrame> {
    vec![
        raw("BCHN", "0000000042"),
        raw("PREP", "1"),
        raw("BFCD", mode2(&RYE, "А0")),
        raw("COMP", comp(0, 2500, [0, 2500, 0, 0], "")),
    ]
}

/// A cash withdrawal by card of 500.00 (fee 5.00), paid on form `form`.
fn withdrawal_frames(form: usize, paid: u64) -> Vec<RawFrame> {
    let cshg = [
        num(50_000, 9),
        num(500, 9),
        prefixed("BANK"),
        prefixed("T0002"),
        prefixed("****2222"),
        prefixed("MC"),
        prefixed("AUTH01"),
        prefixed("RRN000777"),
        "0".to_string(),
        "1".to_string(),
        "0000".to_string(),
    ]
    .concat();
    let mut forms = [0; 4];
    forms[form] = paid;
    vec![
        raw("PREP", "1"),
        raw("CSHG", cshg),
        raw("COMP", comp(0, 0, forms, "")),
    ]
}

// ── Goldens ──────────────────────────────────────────────────────────────

#[test]
fn a_sale_becomes_the_golden_sell() {
    let key = key(12);
    let mirrored = receipt(&sale_frames(), None, &maps(), envelope(&key)).expect("translates");
    assert_golden(
        "sell.json",
        include_str!("golden/canonical/sell.json"),
        &mirrored.command,
    );
    assert_eq!(
        mirrored.notes,
        ["the receipt had adjustments on the device: mDIS (discount)"]
    );
    assert!(!mirrored.zero_receipt);
    assert!(!mirrored.cash_rounded);
}

#[test]
fn a_return_becomes_the_golden_return_with_the_reference_given() {
    let key = key(20);
    let mirrored = receipt(
        &return_frames(),
        Some("TEST-REF-0042"),
        &maps(),
        envelope(&key),
    )
    .expect("translates");
    assert_golden(
        "return.json",
        include_str!("golden/canonical/return.json"),
        &mirrored.command,
    );
    assert!(mirrored.notes.is_empty(), "{:?}", mirrored.notes);
}

#[test]
fn a_return_whose_receipt_has_no_reference_goes_without_one_and_says_so() {
    let key = key(20);
    let mirrored = receipt(&return_frames(), None, &maps(), envelope(&key)).expect("translates");
    assert_eq!(mirrored.command.return_check_number, None);
    assert_eq!(mirrored.notes.len(), 1, "{:?}", mirrored.notes);
    assert!(mirrored.notes[0].contains("BCHN"), "{:?}", mirrored.notes);
}

#[test]
fn a_cash_withdrawal_receipt_becomes_the_golden_cash_advance() {
    let key = key(30);
    let mirrored =
        receipt(&withdrawal_frames(1, 50_000), None, &maps(), envelope(&key)).expect("translates");
    assert_golden(
        "cash_advance.json",
        include_str!("golden/canonical/cash_advance.json"),
        &mirrored.command,
    );
}

#[test]
fn commands_on_their_own_become_the_golden_requests() {
    for (text, frame, golden) in [
        (
            "CAIOI0000150000Розмінна монета",
            3,
            include_str!("golden/canonical/service_in.json"),
        ),
        (
            "CAIOO0000050000Інкасація",
            40,
            include_str!("golden/canonical/service_out.json"),
        ),
        ("nrep", 2, include_str!("golden/canonical/shift_open.json")),
        ("NREP", 60, include_str!("golden/canonical/z_report.json")),
        ("ZREP", 59, include_str!("golden/canonical/x_report.json")),
    ] {
        let key = key(frame);
        let Ok(Translation::Mirror(mirrored)) = command(text, envelope(&key)) else {
            panic!("{text}: not mirrored: {:?}", command(text, envelope(&key)));
        };
        assert_golden(text, golden, &mirrored.command);
        assert!(!mirrored.zero_receipt, "{text}");
    }
}

#[test]
fn a_zero_receipt_opens_the_shift_and_is_marked_as_one() {
    let key = key(2);
    let Ok(Translation::Mirror(mirrored)) = command("NULL", envelope(&key)) else {
        panic!("NULL not mirrored");
    };
    assert_golden(
        "NULL",
        include_str!("golden/canonical/shift_open.json"),
        &mirrored.command,
    );
    assert!(mirrored.zero_receipt);
}

#[test]
fn what_is_not_carried_is_said_and_changes_nothing_sent() {
    // Free text in the receipt, extended payment ids (FOPL) and an RRN.
    let mut frames = sale_frames();
    frames.insert(3, raw("TEXT", "110Дякуємо"));
    frames.insert(8, raw("FOPL", "0012"));
    let last = frames.len() - 1;
    frames[last] = raw("COMP", comp(11_000, 0, [7000, 5000, 0, 0], "R1"));
    let key = key(12);
    let mirrored = receipt(&frames, None, &maps(), envelope(&key)).expect("translates");
    assert_golden(
        "sell.json (with TEXT, FOPL, RRN)",
        include_str!("golden/canonical/sell.json"),
        &mirrored.command,
    );
    let notes = mirrored.notes.join(" | ");
    assert_eq!(mirrored.notes.len(), 4, "{notes}");
    for word in ["mDIS", "TEXT", "FOPL", "RRN"] {
        assert!(notes.contains(word), "{word}: {notes}");
    }
    assert!(!notes.contains("Дякуємо"), "names only: {notes}");
}

/// `FINF` goes before its line and into that line's name; the longest name is what a line of
/// mode 2 can carry itself, 24 + 104 characters.
#[test]
fn an_extra_name_is_put_after_the_name_of_its_line() {
    let key = key(12);
    let sent = |extra: String| {
        let frames = inserted(sale_frames(), 3, raw("FINF", extra));
        receipt(&frames, None, &maps(), envelope(&key)).expect("translates")
    };
    let mirrored = sent("пастеризоване ".to_string());
    let goods = &mirrored.command.payload.goods;
    assert_eq!(goods[0].name, "Пиво світле 0.5 пастеризоване");
    assert_eq!(goods[0].uktzed.as_deref(), Some("2203001000"));
    assert_eq!(goods[1].name, "Хліб", "the next line only");
    assert_eq!(mirrored.notes.len(), 1, "{:?}", mirrored.notes);

    // 15 characters of name, a space, 112 more: exactly 128, whole. One more is cut, and said.
    let whole = sent("ж".repeat(112));
    assert_eq!(chars(&whole.command.payload.goods[0].name), 128);
    assert_eq!(whole.notes.len(), 1, "{:?}", whole.notes);
    let cut = sent("ж".repeat(113));
    assert_eq!(
        cut.command.payload.goods[0].name,
        whole.command.payload.goods[0].name
    );
    assert!(
        cut.notes.iter().any(|note| note.contains("FINF")),
        "{:?}",
        cut.notes
    );
}

/// The same line in article mode 0 and in mode 2 gives the same request, sold and returned.
#[test]
fn a_line_of_article_mode_0_is_translated_as_the_same_line_of_mode_2() {
    let key = key(8);
    let line = LineSpec {
        name: "0401#Молоко відбірне пастеризоване",
        sum: 3207,
        price: 2599,
        quantity: 1234,
        divisible: true,
        article: 35_999,
        adjustment: Some(('+', "Пакування", 100)),
    };
    let slots = [
        "А02000", NO_SLOT, NO_SLOT, "Г00500", NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT,
    ];
    for (mode_0, mode_2, close) in [
        ("FISC", "FICD", comp(3307, 0, [3307, 0, 0, 0], "")),
        ("BFIS", "BFCD", comp(0, 3307, [3307, 0, 0, 0], "")),
    ] {
        let sent = |frame: RawFrame| {
            let frames = [raw("PREP", ""), frame, raw("COMP", close.clone())];
            receipt(&frames, None, &maps(), envelope(&key)).expect("translates")
        };
        let short = sent(raw(mode_0, mode0(&line, &slots)));
        assert_eq!(short, sent(raw(mode_2, mode2(&line, "АГ"))), "{mode_0}");
        let goods = &short.command.payload.goods[0];
        assert_eq!(goods.article_code, Some(35_999));
        assert_eq!(goods.quantity_milli, 1234);
        assert_eq!(goods.tax_group_1, 4);
        assert_eq!(goods.name, "Молоко відбірне пастеризоване");
    }
}

#[test]
fn a_zero_line_is_left_to_the_gateway_to_judge() {
    let bag = LineSpec {
        name: "Пакет",
        sum: 0,
        price: 0,
        quantity: 1,
        divisible: false,
        article: 9,
        adjustment: None,
    };
    let frames = vec![
        raw("PREP", "1"),
        raw("FICD", mode2(&bag, "А0")),
        raw("FISC", mode0(&BREAD, &SLOTS_A)),
        raw("COMP", comp(3207, 0, [3207, 0, 0, 0], "")),
    ];
    let key = key(5);
    let mirrored = receipt(&frames, None, &maps(), envelope(&key)).expect("translates");
    assert_eq!(mirrored.command.payload.goods[0].price_kopecks, 0);
    assert_eq!(mirrored.command.payload.goods.len(), 2);
}

#[test]
fn a_calc_order_that_says_what_the_line_says_is_accepted() {
    let mut frames = sale_frames();
    frames.insert(3, raw("NLPR", "АГ"));
    let key = key(12);
    let mirrored = receipt(&frames, None, &maps(), envelope(&key)).expect("translates");
    assert_golden(
        "sell.json (with NLPR)",
        include_str!("golden/canonical/sell.json"),
        &mirrored.command,
    );
}

// ── Refusals: the frame, its opcode, the field ──────────────────────────

fn refusal(
    frames: &[RawFrame],
    reference: Option<&str>,
) -> (usize, String, &'static str, &'static str) {
    let key = key(99);
    let refusal = receipt(frames, reference, &maps(), envelope(&key)).expect_err("refused");
    (
        refusal.frame_index,
        refusal.opcode.clone(),
        refusal.field,
        refusal.reason.code(),
    )
}

fn with(frames: Vec<RawFrame>, index: usize, frame: RawFrame) -> Vec<RawFrame> {
    let mut frames = frames;
    frames[index] = frame;
    frames
}

fn inserted(frames: Vec<RawFrame>, index: usize, frame: RawFrame) -> Vec<RawFrame> {
    let mut frames = frames;
    frames.insert(index, frame);
    frames
}

fn expect(frames: &[RawFrame], want: (usize, &str, &str, &str)) {
    let (index, opcode, field, code) = refusal(frames, None);
    assert_eq!(
        (index, opcode.as_str(), field, code),
        want,
        "frames: {frames:#?}"
    );
}

#[test]
fn a_line_sum_that_is_not_quantity_times_price_is_refused() {
    let beer = LineSpec { sum: 8501, ..BEER };
    let frames = with(sale_frames(), 3, raw("FICD", mode2(&beer, "АГ")));
    expect(&frames, (3, "FICD", "sum", "LINE_SUM"));
}

#[test]
fn tax_letters_the_map_does_not_hold_are_refused() {
    let slots = [
        NO_SLOT, "Б02000", NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT,
    ];
    let frames = with(sale_frames(), 4, raw("FISC", mode0(&BREAD, &slots)));
    expect(&frames, (4, "FISC", "tax_group", "TAX_LETTERS_NOT_MAPPED"));
}

#[test]
fn a_tax_added_on_top_of_the_price_is_refused() {
    let slots = [
        "А12000", NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT,
    ];
    let frames = with(sale_frames(), 4, raw("FISC", mode0(&BREAD, &slots)));
    expect(&frames, (4, "FISC", "tax_kind", "TAX_NOT_INCLUDED"));
}

/// An `NLPR` that orders the line's own two taxes is no refusal, whichever way round (see
/// `a_line_is_mapped_by_its_letters_in_calculation_order`); one that does not order exactly
/// them is.
#[test]
fn a_calc_order_other_than_the_lines_is_refused() {
    // The line is АГ: a letter it does not carry, first or second, and one of its two twice.
    for order in ["БА", "АБ", "БВ", "АА", "ГГ"] {
        let frames = inserted(sale_frames(), 3, raw("NLPR", order));
        expect(&frames, (3, "NLPR", "tax_order", "CALC_ORDER"));
    }
    // A line with one tax, or none, has nothing to order.
    for letters in ["А0", "0А", "00"] {
        let frames = vec![
            raw("PREP", "1"),
            raw("NLPR", "ГА"),
            raw("FICD", mode2(&RYE, letters)),
            raw("COMP", comp(2500, 0, [2500, 0, 0, 0], "")),
        ];
        expect(&frames, (1, "NLPR", "tax_order", "CALC_ORDER"));
    }
    // A letter outside А…З is refused as such, before the order is looked at.
    let frames = inserted(sale_frames(), 3, raw("NLPR", "А0"));
    expect(&frames, (3, "NLPR", "tax_group", "UNKNOWN_TAX_LETTER"));
}

/// The real device's excise line: letters `АБ`, and before it an `NLPR` `БА` — Б (excise) is
/// calculated first.
fn excise_frames(order: Option<&str>) -> Vec<RawFrame> {
    let mut frames = vec![
        raw("PREP", "1"),
        raw("FICD", mode2(&RYE, "АБ")),
        raw("COMP", comp(2500, 0, [2500, 0, 0, 0], "")),
    ];
    if let Some(order) = order {
        frames.insert(1, raw("NLPR", order));
    }
    frames
}

#[test]
fn a_line_is_mapped_by_its_letters_in_calculation_order() {
    let maps = |keys: &[(&str, u8)]| Maps {
        tax: keys
            .iter()
            .map(|(key, group)| ((*key).to_string(), *group))
            .collect(),
        ..maps()
    };
    let key = key(3);
    let group = |order: Option<&str>, maps: &Maps| {
        receipt(&excise_frames(order), None, maps, envelope(&key)).map(|mirrored| {
            let line = &mirrored.command.payload.goods[0];
            assert_eq!(line.tax_group_2, 0);
            line.tax_group_1
        })
    };
    // Both orders mapped: each line takes its own.
    let both = maps(&[("БА", 4), ("АБ", 5)]);
    assert_eq!(group(Some("БА"), &both), Ok(4));
    assert_eq!(group(Some("АБ"), &both), Ok(5));
    assert_eq!(group(None, &both), Ok(5), "no NLPR: as the line gives them");
    // One order mapped: the other is not guessed from it, and the refusal names what is missing.
    for (order, mapped, missing) in [
        (Some("БА"), "АБ", "БА"),
        (Some("АБ"), "БА", "АБ"),
        (None, "БА", "АБ"),
    ] {
        let refusal = group(order, &maps(&[(mapped, 4), ("А", 1), ("Б", 2)])).expect_err("refused");
        assert_eq!(refusal.opcode, "FICD", "{order:?}");
        assert_eq!(refusal.field, "tax_group", "{order:?}");
        assert_eq!(refusal.reason.code(), "TAX_LETTERS_NOT_MAPPED");
        assert_eq!(
            refusal.reason,
            RefusalReason::TaxLettersNotMapped(missing.to_string()),
            "{order:?}"
        );
    }
}

#[test]
fn a_payment_form_the_map_does_not_hold_is_refused() {
    let frames = with(
        sale_frames(),
        7,
        raw("COMP", comp(11_000, 0, [7000, 0, 5000, 0], "")),
    );
    expect(
        &frames,
        (7, "COMP", "payment_form", "PAYMENT_FORM_NOT_MAPPED"),
    );
}

#[test]
fn a_card_slip_for_a_form_the_close_does_not_pay_is_refused() {
    let frames = with(
        sale_frames(),
        7,
        raw("COMP", comp(11_000, 0, [12_000, 0, 0, 0], "")),
    );
    expect(&frames, (6, "PSDt", "payment_form", "SLIP_WITHOUT_PAYMENT"));
}

#[test]
fn sale_and_return_lines_in_one_receipt_are_refused() {
    // The return line after the discount, so that the discount stays on the sale side and
    // both totals add up: only the mix is wrong.
    let frames = inserted(sale_frames(), 6, raw("BFCD", mode2(&RYE, "А0")));
    let frames = with(
        frames,
        8,
        raw("COMP", comp(11_000, 2500, [7000, 5000, 0, 0], "")),
    );
    expect(&frames, (6, "BFCD", "direction", "MIXED_DIRECTIONS"));
}

#[test]
fn a_return_reference_on_a_sale_is_refused() {
    let frames = inserted(sale_frames(), 0, raw("BCHN", "0000000042"));
    expect(
        &frames,
        (0, "BCHN", "return_reference", "REFERENCE_ON_SALE"),
    );
    // And a reference the caller gives for a sale.
    let (index, opcode, field, code) = refusal(&sale_frames(), Some("TEST-REF"));
    assert_eq!(
        (index, opcode.as_str(), field, code),
        (7, "COMP", "return_reference", "REFERENCE_ON_SALE")
    );
}

/// Every kind of receipt adjustment is translated since; what is still refused is one that does
/// not fit the lines it names.
#[test]
fn receipt_adjustments_other_than_one_plain_discount_are_refused() {
    let no_such_line = with(
        sale_frames(),
        5,
        raw("mDIS", receipt_adjustment(207, "Б0", "Знижка")),
    );
    expect(
        &no_such_line,
        (5, "mDIS", "tax_group", "ADJUSTMENT_GROUP_HAS_NO_LINES"),
    );
    // The bread (А) comes to 32.07: 32.08 off it is refused, 32.07 is not.
    let sale = |off: u64| {
        let due = 8000 + 3207 - off;
        let frames = with(
            sale_frames(),
            5,
            raw("mSRT", receipt_adjustment(off, "А0", "")),
        );
        with(
            frames,
            7,
            raw("COMP", comp(due, 0, [due - 5000, 5000, 0, 0], "")),
        )
    };
    expect(
        &sale(3208),
        (5, "mSRT", "amount", "ADJUSTMENT_EXCEEDS_GROUP"),
    );
    let key = key(12);
    let whole = receipt(&sale(3207), None, &maps(), envelope(&key)).expect("translates");
    assert_eq!(
        whole.command.payload.goods[1].discount,
        off("Подарунковий сертифікат", 3207)
    );
}

// ── Receipt adjustments ─────────────────────────────────────────────────

/// As the request has it: the lines without one are `None` in the same list.
#[allow(clippy::unnecessary_wraps)]
fn off(name: &str, amount_kopecks: u64) -> Option<Discount> {
    Some(Discount {
        direction: DiscountDirection::Discount,
        name: name.to_string(),
        amount_kopecks,
    })
}

#[allow(clippy::unnecessary_wraps)]
fn on(name: &str, amount_kopecks: u64) -> Option<Discount> {
    Some(Discount {
        direction: DiscountDirection::Markup,
        name: name.to_string(),
        amount_kopecks,
    })
}

/// A sale of `lines` (mode 2, one piece each: price, letters, own discount) with `adjustments`
/// (opcode, amount, letters, description), paid `total` in cash.
fn adjusted(
    lines: &[(u64, &str, Adjustment)],
    adjustments: &[(&str, u64, &str, &str)],
    total: u64,
) -> Vec<RawFrame> {
    let mut frames = vec![raw("PREP", "1")];
    for (article, (price, letters, adjustment)) in (1..).zip(lines) {
        let line = LineSpec {
            name: "Товар",
            sum: *price,
            price: *price,
            quantity: 1,
            divisible: false,
            article,
            adjustment: *adjustment,
        };
        frames.push(raw("FICD", mode2(&line, letters)));
    }
    for (opcode, amount, letters, description) in adjustments {
        frames.push(raw(
            opcode,
            receipt_adjustment(*amount, letters, description),
        ));
    }
    frames.push(raw("COMP", comp(total, 0, [total, 0, 0, 0], "")));
    frames
}

fn translated(frames: &[RawFrame]) -> Mirrored {
    let key = key(7);
    receipt(frames, None, &maps(), envelope(&key)).unwrap_or_else(|e| panic!("{e}\n{frames:#?}"))
}

fn line_discounts(mirrored: &Mirrored) -> Vec<Option<Discount>> {
    mirrored
        .command
        .payload
        .goods
        .iter()
        .map(|line| line.discount.clone())
        .collect()
}

/// What the adjusted lines and the receipt's own discount come to is the declared total.
fn assert_adds_up(mirrored: &Mirrored) {
    let signed = |discount: &Option<Discount>| match discount {
        None => 0,
        Some(d) => {
            let amount = i64::try_from(d.amount_kopecks).expect("small");
            match d.direction {
                DiscountDirection::Discount => -amount,
                DiscountDirection::Markup => amount,
            }
        }
    };
    let payload = &mirrored.command.payload;
    let lines: i64 = payload
        .goods
        .iter()
        .map(|line| i64::try_from(line.price_kopecks).expect("small") + signed(&line.discount))
        .sum();
    assert_eq!(
        lines + signed(&payload.discount),
        i64::try_from(payload.totals.sale_kopecks).expect("small")
    );
}

#[test]
fn a_reduction_on_tax_letters_is_split_over_their_lines_to_the_last_kopeck() {
    // 1.00 off three lines of 10.00 on А: 33.33… each, the odd kopeck on the first. The line
    // on АГ and the untouched receipt discount stay as they are.
    let frames = adjusted(
        &[
            (1000, "А0", None),
            (1000, "АГ", None),
            (1000, "А0", None),
            (1000, "А0", None),
        ],
        &[("mDIS", 100, "А0", "Знижка на ПДВ")],
        3900,
    );
    let mirrored = translated(&frames);
    assert_eq!(
        line_discounts(&mirrored),
        [
            off("Знижка на ПДВ", 34),
            None,
            off("Знижка на ПДВ", 33),
            off("Знижка на ПДВ", 33),
        ]
    );
    assert_eq!(mirrored.command.payload.discount, None);
    assert_adds_up(&mirrored);
    assert_eq!(
        mirrored.notes,
        ["the receipt had adjustments on the device: mDIS (discount, on tax letters А)"]
    );

    // In proportion to the lines: 1.00 off 1.00 + 2.00 + 4.00 is 14.29, 28.57, 57.14 — the
    // odd kopeck goes to the largest remainder (the second), not to the largest line.
    let frames = adjusted(
        &[(100, "А0", None), (200, "А0", None), (400, "А0", None)],
        &[("mBNS", 100, "А0", "")],
        600,
    );
    let mirrored = translated(&frames);
    assert_eq!(
        line_discounts(&mirrored),
        [off("Бонуси", 14), off("Бонуси", 29), off("Бонуси", 57)]
    );
    assert_adds_up(&mirrored);
}

#[test]
fn an_increase_on_tax_letters_is_a_markup_of_their_lines() {
    let frames = adjusted(
        &[(1000, "А0", None), (3000, "А0", None), (500, "АГ", None)],
        &[("SERT", 200, "А0", ""), ("CLCR", 5, "АГ", "Картка")],
        4705,
    );
    let mirrored = translated(&frames);
    assert_eq!(
        line_discounts(&mirrored),
        [
            on("Подарунковий сертифікат", 50),
            on("Подарунковий сертифікат", 150),
            on("Картка", 5),
        ]
    );
    assert_adds_up(&mirrored);
}

/// Each of the eleven names, alone and without letters: which way it goes and what it is called
/// when the device was given no description.
#[test]
fn every_kind_of_adjustment_goes_its_own_way_under_its_own_name() {
    for (opcode, reduces, name) in [
        ("mDIS", true, "Знижка"),
        ("mSRT", true, "Подарунковий сертифікат"),
        ("SERT", false, "Подарунковий сертифікат"),
        ("mBNS", true, "Бонуси"),
        ("BONS", false, "Бонуси"),
        ("mCLC", true, "Клубна картка"),
        ("CLCR", false, "Клубна картка"),
        ("mAVN", true, "Аванс"),
        ("AVNS", false, "Аванс"),
        ("BAAR", true, "Аванс"),
        ("BAAV", false, "Аванс"),
    ] {
        let (total, want) = if reduces {
            (900, off(name, 100))
        } else {
            (1100, on(name, 100))
        };
        let frames = adjusted(&[(1000, "А0", None)], &[(opcode, 100, "00", "  ")], total);
        let mirrored = translated(&frames);
        assert_eq!(mirrored.command.payload.discount, want, "{opcode}");
        assert_eq!(line_discounts(&mirrored), [None], "{opcode}");
        assert_eq!(mirrored.notes.len(), 1, "{opcode}");
        assert!(mirrored.notes[0].contains(opcode), "{:?}", mirrored.notes);
    }
}

#[test]
fn adjustments_without_tax_letters_are_netted_into_one_under_the_first_name() {
    let lines: &[(u64, &str, Adjustment)] = &[(1000, "А0", None)];
    for (adjustments, total, want) in [
        (
            vec![
                ("mBNS", 300, "00", "Бонуси клієнта"),
                ("SERT", 120, "00", "Сертифікат"),
            ],
            820,
            off("Бонуси клієнта", 180),
        ),
        (
            vec![("mDIS", 100, "00", ""), ("BONS", 250, "00", "")],
            1150,
            on("Знижка", 150),
        ),
        (
            vec![("mDIS", 100, "00", "А"), ("BAAV", 100, "00", "Б")],
            1000,
            None,
        ),
        // One with a sum of nothing gives no name either.
        (
            vec![("mDIS", 0, "00", "А"), ("mAVN", 40, "00", "Б")],
            960,
            off("Б", 40),
        ),
    ] {
        let mirrored = translated(&adjusted(lines, &adjustments, total));
        assert_eq!(
            mirrored.command.payload.discount, want,
            "{adjustments:?}: {:?}",
            mirrored.notes
        );
        assert_adds_up(&mirrored);
        for (opcode, ..) in &adjustments {
            assert!(mirrored.notes[0].contains(opcode), "{:?}", mirrored.notes);
        }
    }
}

#[test]
fn a_lines_own_discount_is_netted_with_an_adjustment_on_its_letters() {
    // 10.00 − 2.00 of its own = 8.00, and 2.00: 1.00 off the two is 0.80 and 0.20.
    let frames = adjusted(
        &[(1000, "А0", Some(('-', "Акція", 200))), (200, "А0", None)],
        &[("mCLC", 100, "А0", "Картка")],
        900,
    );
    let mirrored = translated(&frames);
    assert_eq!(
        line_discounts(&mirrored),
        [off("Акція", 280), off("Картка", 20)]
    );
    assert_adds_up(&mirrored);

    // A markup of its own turned into a discount, and one taken off whole.
    let frames = adjusted(
        &[
            (1000, "А0", Some(('+', "Доставка", 50))),
            (100, "АГ", Some(('+', "Доставка", 50))),
        ],
        &[("mDIS", 80, "А0", ""), ("mDIS", 50, "АГ", "")],
        1070,
    );
    let mirrored = translated(&frames);
    assert_eq!(line_discounts(&mirrored), [off("Доставка", 30), None]);
    assert_adds_up(&mirrored);

    // Two adjustments one after another: the second sees what the first left.
    let twice = |second: u64| {
        adjusted(
            &[(1000, "А0", None), (500, "АГ", None)],
            &[("mDIS", 900, "А0", "Перша"), ("mBNS", second, "А0", "")],
            600 - second,
        )
    };
    let mirrored = translated(&twice(100));
    assert_eq!(line_discounts(&mirrored), [off("Перша", 1000), None]);
    expect(
        &twice(101),
        (4, "mBNS", "amount", "ADJUSTMENT_EXCEEDS_GROUP"),
    );
}

/// A line's letters have an order, from its `NLPR`; an adjustment has no way to say one. Which
/// lines it is on goes by the letters alone — all of them, and as many.
#[test]
fn an_adjustment_finds_its_lines_by_their_letters_in_either_order() {
    let maps = Maps {
        tax: BTreeMap::from([("БА".to_string(), 4), ("А".to_string(), 1)]),
        ..maps()
    };
    let key = key(3);
    // Three lines of 10.00 on АБ, each taxed Б first, then А; one on А.
    let sale = |letters: &str| {
        let mut frames = adjusted(
            &[
                (1000, "АБ", None),
                (1000, "АБ", None),
                (1000, "АБ", None),
                (1000, "А0", None),
            ],
            &[("mDIS", 100, letters, "")],
            3900,
        );
        for line in [3, 2, 1] {
            frames.insert(line, raw("NLPR", "БА"));
        }
        receipt(&frames, None, &maps, envelope(&key))
    };
    for letters in ["АБ", "БА"] {
        let discounts = sale(letters).map(|mirrored| {
            assert_adds_up(&mirrored);
            line_discounts(&mirrored)
        });
        assert_eq!(
            discounts,
            Ok(vec![
                off("Знижка", 34),
                off("Знижка", 33),
                off("Знижка", 33),
                None
            ]),
            "{letters}"
        );
    }
    for letters in ["Б0", "ББ", "АА", "АГ"] {
        let refusal = sale(letters).expect_err("refused");
        assert_eq!(
            refusal.reason.code(),
            "ADJUSTMENT_GROUP_HAS_NO_LINES",
            "{letters}"
        );
    }
}

#[test]
fn an_adjustment_of_a_return_reduces_the_return() {
    let frames = vec![
        raw("PREP", "1"),
        raw("BFCD", mode2(&RYE, "А0")),
        raw("mBNS", receipt_adjustment(500, "А0", "")),
        raw("COMP", comp(0, 2000, [2000, 0, 0, 0], "")),
    ];
    let mirrored = translated(&frames);
    assert_eq!(line_discounts(&mirrored), [off("Бонуси", 500)]);
    assert_eq!(mirrored.command.payload.totals.return_kopecks, 2000);
}

// ── Closing ──────────────────────────────────────────────────────────────

/// `comp`: sale 10, return 10, then (form 2, amount 10) for each form paid, then `TR`, the
/// length of the RRN and the RRN.
fn comp_extended(sale: u64, forms: &[(u64, u64)], rrn: Option<&str>) -> String {
    let mut body = format!("{}{}", num(sale, 10), num(0, 10));
    for (form, amount) in forms {
        body += &num(*form, 2);
        body += &num(*amount, 10);
    }
    if let Some(rrn) = rrn {
        body += "TR";
        body += &prefixed(rrn);
    }
    body
}

#[test]
fn a_mixed_payment_is_translated_form_by_form_from_both_closes() {
    let key = key(12);
    let maps = Maps {
        payment: BTreeMap::from([
            (0, PaymentTarget::Cash),
            (2, PaymentTarget::Cashless1),
            (3, PaymentTarget::Cashless2),
            (7, PaymentTarget::Form(9)),
        ]),
        ..maps()
    };
    let sold = |close: RawFrame| {
        let frames = [
            raw("PREP", "1"),
            raw("FICD", mode2(&RYE, "А0")),
            raw("FOPL", "000012000000"),
            close,
        ];
        receipt(&frames, None, &maps, envelope(&key))
    };
    let paid = |mirrored: &Mirrored| -> Value {
        serde_json::to_value(&mirrored.command.payload.payments).expect("serialises")
    };

    // COMP has forms 0..3; the extended id of form 2 is a note, not money.
    let upper = sold(raw("COMP", comp(2500, 0, [1000, 0, 1200, 300], ""))).expect("translates");
    assert_eq!(
        paid(&upper),
        serde_json::json!([
            {"type": "CASH", "amount_kopecks": 1000},
            {"type": "CASHLESS_1", "amount_kopecks": 1200},
            {"type": "CASHLESS_2", "amount_kopecks": 300},
        ])
    );
    assert_eq!(upper.notes.len(), 1, "{:?}", upper.notes);
    assert!(upper.notes[0].contains("FOPL"), "{:?}", upper.notes);

    // comp has any of 0..19; a form named with nothing is no payment.
    let lower = sold(raw(
        "comp",
        comp_extended(
            2500,
            &[(0, 1000), (2, 1200), (5, 0), (7, 300)],
            Some("000123"),
        ),
    ))
    .expect("translates");
    assert_eq!(
        paid(&lower),
        serde_json::json!([
            {"type": "CASH", "amount_kopecks": 1000},
            {"type": "CASHLESS_1", "amount_kopecks": 1200},
            {"type": "FORM", "amount_kopecks": 300, "form_index": 9},
        ])
    );
    let notes = lower.notes.join(" | ");
    assert!(notes.contains("FOPL") && notes.contains("RRN"), "{notes}");

    // A form the map does not hold is refused, as from COMP.
    let refusal = sold(raw("comp", comp_extended(2500, &[(4, 2500)], None))).expect_err("refused");
    assert_eq!(refusal.opcode, "comp");
    assert_eq!(refusal.reason, RefusalReason::PaymentFormNotMapped(4));
}

// ── Cash rounding ────────────────────────────────────────────────────────

/// A sale (or a return) of 25.00 paid `cash` on a device that may round by `limit`.
fn rounded(returned: bool, cash: u64, limit: Option<u64>) -> Result<Mirrored, &'static str> {
    let (opcode, sale, back) = if returned {
        ("BFCD", 0, 2500)
    } else {
        ("FICD", 2500, 0)
    };
    let frames = [
        raw("PREP", "1"),
        raw(opcode, mode2(&RYE, "А0")),
        raw("COMP", comp(sale, back, [cash, 0, 0, 0], "")),
    ];
    let key = key(4);
    receipt_rounded(&frames, None, &maps(), envelope(&key), limit).map_err(|refusal| {
        assert_eq!((refusal.frame_index, refusal.field), (2, "payments"));
        refusal.reason.code()
    })
}

#[test]
fn cash_rounded_up_is_sent_and_marked_and_rounded_down_is_refused_by_name() {
    // Above the total: change for the gateway — marked, unless it cannot be a rounding.
    for (cash, limit, marked) in [
        (2500, Some(50), false),
        (2505, Some(50), true),
        (2550, Some(50), true),
        (2551, Some(50), false),
        (2505, None, false),
    ] {
        let mirrored = rounded(false, cash, limit).expect("translates");
        assert_eq!(mirrored.cash_rounded, marked, "{cash} {limit:?}");
        assert_eq!(mirrored.command.payload.payments[0].amount_kopecks, cash);
    }
    // Below it the gateway would see an underpayment.
    for (cash, limit, code) in [
        (2495, Some(50), "CASH_ROUNDED"),
        (2450, Some(50), "CASH_ROUNDED"),
        (2449, Some(50), "PAYMENT_MISMATCH"),
        (2495, None, "PAYMENT_MISMATCH"),
    ] {
        assert_eq!(rounded(false, cash, limit), Err(code), "{cash} {limit:?}");
    }
    // A return gives no change, so neither way can be sent.
    assert_eq!(rounded(true, 2505, Some(50)), Err("CASH_ROUNDED"));
    assert_eq!(rounded(true, 2495, Some(50)), Err("CASH_ROUNDED"));
    assert!(!rounded(true, 2500, Some(50)).expect("sent").cash_rounded);
}

#[test]
fn only_cash_is_rounded() {
    let frames = with(
        return_frames(),
        3,
        raw("COMP", comp(0, 2500, [0, 2495, 0, 0], "")),
    );
    let key = key(4);
    let refusal = receipt_rounded(&frames, None, &maps(), envelope(&key), Some(50))
        .expect_err("a card is not rounded");
    assert_eq!(refusal.reason.code(), "PAYMENT_MISMATCH");
}

#[test]
fn the_rounding_allowed_is_followed_from_the_commands() {
    let mut rounding = CashRounding::default();
    assert_eq!(rounding.limit(), None, "forbidden until allowed");
    for (text, limit) in [
        ("PZKR050", None),
        ("SZKR1", Some(50)),
        ("PZKR", Some(50)),
        ("PZKR009", Some(9)),
        ("KASS", Some(9)),
        ("SZKR0", None),
        ("SZKR1", Some(9)),
    ] {
        rounding.follow(text);
        assert_eq!(rounding.limit(), limit, "after {text}");
    }
    // Allowed, and the largest never said: the widest the command can say.
    let mut rounding = CashRounding::default();
    rounding.follow("SZKR1");
    assert_eq!(rounding.limit(), Some(999));
}

#[test]
fn a_modifier_that_reaches_no_line_is_refused() {
    let frames = inserted(sale_frames(), 7, raw("TGCD", "4820000000024"));
    expect(&frames, (7, "TGCD", "modifier", "UNATTACHED_MODIFIER"));
}

#[test]
fn a_frame_with_no_place_in_a_mirrored_receipt_is_refused() {
    for opcode in ["CVAL", "XYZW", "CAIO"] {
        let frames = inserted(sale_frames(), 7, raw(opcode, "123"));
        expect(&frames, (7, opcode, "opcode", "UNHANDLED_FRAME"));
    }
}

/// Every name of no fiscal meaning, and the rounding's two settings, inside a receipt: the
/// same request goes out, and a note names the command — its text never.
#[test]
fn what_is_not_fiscal_is_skipped_inside_a_receipt_and_named() {
    let names = opcodes::TABLE
        .iter()
        .flat_map(|group| group.names)
        .copied()
        .filter(|name| opcodes::ignored(name) || *name == "SZKR")
        .collect::<Vec<_>>();
    // The brief's list and the reads, as the format has them.
    for name in [
        "GRBG", "GREN", "TEXT", "PCOD", "GCPR", "GCSZ", "GCLN", "CTXT", "HEAD", "BOTM", "BOTm",
        "COPY", "KASS", "CUTR", "FEED", "BEEP", "DISp", "DIsp", "DBEG", "PRTX", "SLPB", "LUPC",
        "AUPC", "CHQR", "TMOD", "NCDC", "STFL", "PPOD", "TABL", "DEPT", "NPDI", "ZDNM", "ARMO",
        "SVSL", "prds", "pset", "SPAS", "UPAS", "CPNX", "CPCL", "CPPR", "PRBF", "PRFN", "CLBF",
        "CLFN", "FNST", "BFST", "GETD", "ZSTA", "CFOP", "PZKR", "MDMD", "SPKF", "CCAS", "CFIS",
        "GLCN", "CNAL", "ARTD", "XMLS", "XMLX", "ARTZ", "DIZV", "PFOP", "SZKR",
    ] {
        assert!(names.contains(&name), "{name} is not ignored");
    }
    let key = key(12);
    for name in names {
        let frames = inserted(sale_frames(), 4, raw(name, "1секрет"));
        let mirrored = receipt(&frames, None, &maps(), envelope(&key))
            .unwrap_or_else(|e| panic!("{name} refuses the receipt: {e}"));
        assert_golden(
            name,
            include_str!("golden/canonical/sell.json"),
            &mirrored.command,
        );
        assert_eq!(mirrored.notes.len(), 2, "{name}: {:?}", mirrored.notes);
        let note = &mirrored.notes[1];
        assert!(note.contains(name) && !note.contains("секрет"), "{note}");
    }
}

/// What the gateway has no document for is refused inside a receipt too, each by its own code
/// and before any sum of it is looked at.
#[test]
fn what_the_gateway_has_no_document_for_is_refused_by_name_inside_a_receipt() {
    for (opcode, code) in [
        ("PRAV", "ADVANCE_RECEIPT_NOT_SUPPORTED"),
        ("AVLS", "ADVANCE_RECEIPT_NOT_SUPPORTED"),
        ("CAVL", "ADVANCE_RECEIPT_NOT_SUPPORTED"),
        ("PRBA", "ADVANCE_RECEIPT_NOT_SUPPORTED"),
        ("PPRE", "TRANSFER_RECEIPT_NOT_SUPPORTED"),
        ("PSPR", "TRANSFER_RECEIPT_NOT_SUPPORTED"),
        ("PRPR", "TRANSFER_RECEIPT_NOT_SUPPORTED"),
        ("PSUM", "TRANSFER_RECEIPT_NOT_SUPPORTED"),
        ("ARFI", "PROGRAMMED_ARTICLE_NOT_SUPPORTED"),
        ("ARBF", "PROGRAMMED_ARTICLE_NOT_SUPPORTED"),
    ] {
        let frames = [
            raw(opcode, "000000100"),
            raw("COMP", comp(100, 0, [100, 0, 0, 0], "")),
        ];
        expect(&frames, (0, opcode, "opcode", code));
    }
}

#[test]
fn a_cancelled_or_unclosed_receipt_is_refused() {
    let mut cancelled = sale_frames();
    cancelled.push(raw("CANC", ""));
    expect(&cancelled, (8, "CANC", "opcode", "CANCELLED"));
    let mut unclosed = sale_frames();
    unclosed.pop();
    expect(&unclosed, (6, "PSDt", "close", "NOT_CLOSED"));
}

#[test]
fn totals_and_payments_that_do_not_add_up_are_refused() {
    let total = with(
        sale_frames(),
        7,
        raw("COMP", comp(11_001, 0, [7001, 5000, 0, 0], "")),
    );
    expect(&total, (7, "COMP", "sale_total", "TOTAL_MISMATCH"));
    let unpaid = with(sale_frames(), 7, raw("COMP", comp(11_000, 0, [0; 4], "")));
    expect(&unpaid, (7, "COMP", "payments", "NO_PAYMENT"));
    let short = with(
        sale_frames(),
        7,
        raw("COMP", comp(11_000, 0, [1000, 5000, 0, 0], "")),
    );
    expect(&short, (7, "COMP", "payments", "PAYMENT_MISMATCH"));
}

#[test]
fn an_excise_stamp_running_past_its_frame_is_refused() {
    let frames = with(sale_frames(), 1, raw("ACLD", "12ABC"));
    expect(&frames, (1, "ACLD", "stamp", "STAMP_OVERRUN"));
}

#[test]
fn a_frame_that_does_not_parse_is_refused_with_the_parsers_field() {
    let mut body: Vec<char> = mode2(&BEER, "АГ").chars().collect();
    body[24] = 'X'; // the first digit of the line sum
    let frames = with(
        sale_frames(),
        3,
        raw("FICD", body.into_iter().collect::<String>()),
    );
    let (index, opcode, field, code) = refusal(&frames, None);
    assert_eq!(
        (index, opcode.as_str(), field, code),
        (3, "FICD", "sum", "PARSE")
    );
}

#[test]
fn a_cash_withdrawal_of_another_shape_is_refused() {
    let on_cash = withdrawal_frames(0, 50_000);
    expect(
        &on_cash,
        (2, "COMP", "payment_form", "CASH_WITHDRAWAL_SHAPE"),
    );
    let other_sum = withdrawal_frames(1, 49_999);
    expect(&other_sum, (2, "COMP", "payments", "CASH_WITHDRAWAL_SHAPE"));
    let with_goods = inserted(
        withdrawal_frames(1, 50_000),
        1,
        raw("FICD", mode2(&RYE, "А0")),
    );
    expect(&with_goods, (1, "FICD", "opcode", "CASH_WITHDRAWAL_SHAPE"));
}

#[test]
fn a_service_cash_command_that_does_not_parse_is_refused() {
    let key = key(1);
    let refusal = command("CAIOX0000000100", envelope(&key)).expect_err("refused");
    assert_eq!(refusal.opcode, "CAIO");
    assert_eq!(refusal.field, "parameters");
    assert_eq!(refusal.reason, RefusalReason::BadParameters);
}

// ── What the gateway has no command for ─────────────────────────────────

#[test]
fn what_the_gateway_has_no_command_for_is_named_never_guessed() {
    let key = key(1);
    for (text, code) in [
        ("FIRN00010002", "PERIOD_REPORT"),
        ("IREN00010002", "PERIOD_REPORT"),
        ("FIRP2026120120261216", "PERIOD_REPORT"),
        ("IREP2026120120261216", "PERIOD_REPORT"),
        ("NALG0А2000", "DEVICE_TAX_PROGRAMMING"),
        ("NNAM0ПДВ", "DEVICE_TAX_PROGRAMMING"),
        ("SZKR1", "CASH_ROUNDING"),
        ("PZKR050", "CASH_ROUNDING"),
        ("PRAV1", "ADVANCE_RECEIPT_NOT_SUPPORTED"),
        (
            "AVLS00000010000000100Аванс",
            "ADVANCE_RECEIPT_NOT_SUPPORTED",
        ),
        ("CAVL000000100Аванс", "ADVANCE_RECEIPT_NOT_SUPPORTED"),
        ("PRBA1", "ADVANCE_RECEIPT_NOT_SUPPORTED"),
        ("PPRE", "TRANSFER_RECEIPT_NOT_SUPPORTED"),
        ("PPRE1", "TRANSFER_RECEIPT_NOT_SUPPORTED"),
        ("PSPR", "TRANSFER_RECEIPT_NOT_SUPPORTED"),
        ("PRPR", "TRANSFER_RECEIPT_NOT_SUPPORTED"),
        ("PSUM", "TRANSFER_RECEIPT_NOT_SUPPORTED"),
        ("ARFI", "PROGRAMMED_ARTICLE_NOT_SUPPORTED"),
        ("PREP1", "RECEIPT_FRAME_ALONE"),
        ("BCHN0000000042", "RECEIPT_FRAME_ALONE"),
        ("FICD", "RECEIPT_FRAME_ALONE"),
        ("mDIS000000100", "RECEIPT_FRAME_ALONE"),
        ("COMP0000000000", "RECEIPT_FRAME_ALONE"),
        ("comp0000000000", "RECEIPT_FRAME_ALONE"),
        ("CANC", "RECEIPT_FRAME_ALONE"),
        ("XYZW", "UNKNOWN_OPCODE"),
    ] {
        let opcode: String = text.chars().take(4).collect();
        assert_eq!(
            command(text, envelope(&key)),
            Ok(Translation::NotMirrored { opcode, code }),
            "{text}"
        );
    }
    for text in ["KASS", "ARTZ", "DIZV", "PFOP", "COPY", "PZKR", "MDMD2301BB"] {
        assert!(opcodes::ignored(text), "{text}");
    }
    for name in opcodes::TABLE.iter().flat_map(|group| group.names) {
        let text = if *name == "PZKR" {
            "PZKR".to_string()
        } else {
            format!("{name}0")
        };
        if opcodes::ignored(&text) {
            assert_eq!(
                command(&text, envelope(&key)),
                Ok(Translation::Ignored {
                    opcode: (*name).to_string()
                }),
                "{text}"
            );
        }
    }
}

/// The table and what a command on its own becomes agree for every name: refused under the
/// table's code, a receipt's frame refused as one, or translated.
#[test]
fn every_name_of_the_table_is_ignored_refused_by_its_code_or_translated() {
    let key = key(1);
    let mut names = 0;
    for group in opcodes::TABLE {
        for name in group.names {
            names += 1;
            let text = match *name {
                "CAIO" => "CAIOI0000000100".to_string(),
                "PZKR" => "PZKR050".to_string(),
                name => name.to_string(),
            };
            let got = command(&text, envelope(&key)).expect("no parameters to refuse");
            let agree = match (&got, group.refused) {
                (Translation::NotMirrored { code, .. }, Some(refused)) => *code == refused,
                (Translation::NotMirrored { code, .. }, None) => *code == "RECEIPT_FRAME_ALONE",
                (Translation::Mirror(_), None) => {
                    matches!(group.class, Class::ServiceOperation | Class::Report)
                }
                (Translation::Ignored { .. }, None) => opcodes::ignored(&text),
                (_, Some(_)) => false,
            };
            assert!(agree, "{name} ({:?}): {got:?}", group.class);
        }
    }
    assert!(names > 100, "{names}");
}

#[test]
fn opcodes_are_classed_for_cutting_a_stream_into_operations() {
    for (opcode, class) in [
        ("PREP", OpcodeClass::ReceiptOpen),
        ("BCHN", OpcodeClass::ReturnReference),
        ("FICD", OpcodeClass::ReceiptContent),
        ("BFIS", OpcodeClass::ReceiptContent),
        ("ACLD", OpcodeClass::ReceiptContent),
        ("PSDt", OpcodeClass::ReceiptContent),
        ("mDIS", OpcodeClass::ReceiptContent),
        ("FOPL", OpcodeClass::ReceiptContent),
        ("COMP", OpcodeClass::ReceiptClose),
        ("comp", OpcodeClass::ReceiptClose),
        ("CANC", OpcodeClass::ReceiptCancel),
        ("CONF", OpcodeClass::Status),
        ("DISP", OpcodeClass::Status),
        ("CTXT", OpcodeClass::Status),
        ("KASS", OpcodeClass::Status),
        ("GRBG", OpcodeClass::Status),
        ("CAIO", OpcodeClass::Other),
        ("NREP", OpcodeClass::Other),
        ("SZKR", OpcodeClass::Other),
        ("PRAV", OpcodeClass::Other),
        ("XYZW", OpcodeClass::Other),
    ] {
        assert_eq!(opcode_class(opcode), class, "{opcode}");
    }
}

#[test]
fn payment_targets_read_as_the_command_line_writes_them() {
    for (text, target, index) in [
        ("CASH", PaymentTarget::Cash, 1),
        ("CASHLESS_1", PaymentTarget::Cashless1, 2),
        ("CASHLESS_2", PaymentTarget::Cashless2, 3),
        ("CASHLESS_3", PaymentTarget::Cashless3, 4),
        ("FORM:5", PaymentTarget::Form(5), 5),
        ("FORM:99", PaymentTarget::Form(99), 99),
    ] {
        assert_eq!(PaymentTarget::parse(text), Some(target), "{text}");
        assert_eq!(target.form_index(), index, "{text}");
    }
    for text in [
        "", "cash", "FORM:", "FORM:0", "FORM:100", "FORM:x", "FORM:-1",
    ] {
        assert_eq!(PaymentTarget::parse(text), None, "{text}");
    }
}
