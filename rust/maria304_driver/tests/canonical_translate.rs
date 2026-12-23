//! `session::canonical` — Maria operations → the gateway's request.
//!
//! The requests are pinned as golden JSON files (`tests/golden/canonical/`). The gateway's own
//! test (`rust/prro/tests/ingress_dto_parity.rs`) reads the SAME files into its real request
//! types (`deny_unknown_fields` everywhere) and runs them through its converter, so the two
//! crates cannot drift apart without one of the two tests turning red. The frames are written
//! here field by field from the layout tables of `session::receipt`, as `tests/receipt_parse.rs`
//! does — no recorded receipt exists yet.

use std::collections::BTreeMap;

use maria304_driver::bridge::dto::CanonicalCommand;
use maria304_driver::bridge::RawFrame;
use maria304_driver::session::canonical::{
    command, opcode_class, receipt, Envelope, Maps, OpcodeClass, PaymentTarget, RefusalReason,
    Translation, IGNORED,
};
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
    assert!(mirrored.notes.is_empty(), "{:?}", mirrored.notes);
    assert!(!mirrored.zero_receipt);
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
    // A long name (FINF) before the first line, extended payment ids (FOPL) and an RRN.
    let mut frames = sale_frames();
    frames.insert(3, raw("FINF", "Пиво світле пастеризоване 0.5 л"));
    frames.insert(8, raw("FOPL", "0012"));
    let last = frames.len() - 1;
    frames[last] = raw("COMP", comp(11_000, 0, [7000, 5000, 0, 0], "R1"));
    let key = key(12);
    let mirrored = receipt(&frames, None, &maps(), envelope(&key)).expect("translates");
    assert_golden(
        "sell.json (with FINF, FOPL, RRN)",
        include_str!("golden/canonical/sell.json"),
        &mirrored.command,
    );
    let notes = mirrored.notes.join(" | ");
    assert_eq!(mirrored.notes.len(), 3, "{notes}");
    for word in ["FINF", "FOPL", "RRN"] {
        assert!(notes.contains(word), "{word}: {notes}");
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

#[test]
fn receipt_adjustments_other_than_one_plain_discount_are_refused() {
    let two = inserted(
        with(
            sale_frames(),
            5,
            raw("mDIS", receipt_adjustment(100, "00", "А")),
        ),
        6,
        raw("mDIS", receipt_adjustment(107, "00", "Б")),
    );
    expect(&two, (6, "mDIS", "opcode", "SECOND_RECEIPT_ADJUSTMENT"));
    let by_group = with(
        sale_frames(),
        5,
        raw("mDIS", receipt_adjustment(207, "А0", "Знижка")),
    );
    expect(
        &by_group,
        (5, "mDIS", "tax_group", "RECEIPT_DISCOUNT_BY_TAX_GROUP"),
    );
    let certificate = with(
        sale_frames(),
        5,
        raw("mSRT", receipt_adjustment(207, "00", "Сертифікат")),
    );
    expect(
        &certificate,
        (5, "mSRT", "opcode", "RECEIPT_ADJUSTMENT_NOT_MIRRORED"),
    );
}

#[test]
fn a_modifier_that_reaches_no_line_is_refused() {
    let frames = inserted(sale_frames(), 7, raw("TGCD", "4820000000024"));
    expect(&frames, (7, "TGCD", "modifier", "UNATTACHED_MODIFIER"));
}

#[test]
fn a_frame_with_no_place_in_a_mirrored_receipt_is_refused() {
    let frames = inserted(sale_frames(), 7, raw("PCOD", "123"));
    expect(&frames, (7, "PCOD", "opcode", "UNHANDLED_FRAME"));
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
    for opcode in IGNORED {
        let text = format!("{opcode}0");
        assert_eq!(
            command(&text, envelope(&key)),
            Ok(Translation::Ignored {
                opcode: opcode.to_string()
            }),
            "{text}"
        );
    }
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
        ("CAIO", OpcodeClass::Other),
        ("NREP", OpcodeClass::Other),
        ("KASS", OpcodeClass::Other),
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
