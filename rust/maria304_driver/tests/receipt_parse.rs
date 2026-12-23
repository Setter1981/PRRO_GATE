//! The receipt parser (`session::receipt`) against an encoder written here
//! from the format tables, field by field and left to right, so the tests
//! share no offsets with the parser.
//!
//! Covers round trips for every receipt command and optional part, the
//! excise case, a return with `BCHN`, mixed and extended payments, mode-0
//! lines, Cyrillic at field boundaries, name joining and UKTZED prefix
//! edges, every parse-error path, every `check` issue, and deterministic
//! fuzz loops (no new dependency): arbitrary bytes and mutated receipts
//! never panic, and encode → parse is the identity on generated receipts.

use maria304_driver::bridge::dto::DiscountDirection;
use maria304_driver::bridge::{RawFrame, ReceiptDirection};
use maria304_driver::session::receipt::{
    parse_receipt, AdjustmentKind, CalcOrder, CardSlip, CashWithdrawal, Close, CloseCommand,
    ExciseStamp, GoodsGroup, Issue, Line, LineAdjustment, LineFormat, OtherFrame, ParseErrorKind,
    Payment, Quantity, Receipt, ReceiptAdjustment, TaxGroup, TaxKind, TaxLetter, TaxParam,
};
use maria304_driver::wire::cp866;

// ── Encoder, from the format tables ─────────────────────────────────────

/// The tax letters in device order (CP866 0x80–0x87).
const LETTERS: [char; 8] = ['А', 'Б', 'В', 'Г', 'Д', 'Е', 'Ж', 'З'];
/// Mode-0 article code: thousands as one of these, then 3 digits.
const ARTICLE_THOUSANDS: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";

fn group_letter(group: TaxGroup) -> char {
    let slot = TaxGroup::ALL.iter().position(|g| *g == group).unwrap();
    LETTERS[slot]
}

fn letter(tax: TaxLetter) -> char {
    match tax {
        TaxLetter::Group(group) => group_letter(group),
        TaxLetter::Unknown(other) => other,
    }
}

fn chars(text: &str) -> usize {
    text.chars().count()
}

/// `text` padded with spaces on the right to `width` characters.
fn pad(text: &str, width: usize) -> String {
    assert!(chars(text) <= width, "{text:?} is wider than {width}");
    let mut out = text.to_string();
    out.extend(std::iter::repeat_n(' ', width - chars(text)));
    out
}

/// `value` as exactly `width` decimal digits.
fn num(value: u64, width: usize) -> String {
    let digits = value.to_string();
    assert!(digits.len() <= width, "{value} is wider than {width}");
    format!("{}{digits}", "0".repeat(width - digits.len()))
}

/// Two digits of length in characters, then the text.
fn prefixed(text: &str) -> String {
    format!("{}{text}", num(u64::try_from(chars(text)).unwrap(), 2))
}

fn split_at_char(text: &str, head: usize) -> (String, String) {
    (
        text.chars().take(head).collect(),
        text.chars().skip(head).collect(),
    )
}

fn raw(opcode: &str, body: impl Into<String>) -> RawFrame {
    RawFrame {
        opcode: opcode.to_string(),
        body: body.into(),
    }
}

fn two_letters(taxes: &[TaxLetter]) -> String {
    let first = taxes.first().map_or('0', |t| letter(*t));
    let second = taxes.get(1).map_or('0', |t| letter(*t));
    format!("{first}{second}")
}

fn enc_line_adjustment(adjustment: Option<&LineAdjustment>) -> String {
    match adjustment {
        None => format!("0{}{}", pad("", 13), num(0, 9)),
        Some(a) => {
            let kind = match a.kind {
                DiscountDirection::Discount => '-',
                DiscountDirection::Markup => '+',
            };
            format!("{kind}{}{}", pad(&a.name, 13), num(a.amount, 9))
        }
    }
}

/// `FICD` / `BFCD`: head 24, sum 9, price 9, quantity 6, flag, constant,
/// two tax letters, article 9, discount kind, name 13, amount 9, tail.
fn enc_mode2(line: &Line) -> String {
    let (head, tail) = split_at_char(&line.name, 24);
    let mut body = pad(&head, 24);
    body += &num(line.sum, 9);
    body += &num(line.price, 9);
    body += &num(u64::from(line.quantity.raw), 6);
    body.push(if line.quantity.divisible { '0' } else { '1' });
    body.push(line.reserved);
    body += &two_letters(&line.taxes);
    body += &num(u64::from(line.article), 9);
    body += &enc_line_adjustment(line.adjustment.as_ref());
    body += &tail;
    body
}

/// `FISC` / `BFIS`: head 12, sum 9, price 9, quantity 5, flag, constant,
/// 8 tax slots of 6, article 4, discount kind, name 13, amount 9, tail.
fn enc_mode0(line: &Line) -> String {
    let (head, tail) = split_at_char(&line.name, 12);
    let mut body = pad(&head, 12);
    body += &num(line.sum, 9);
    body += &num(line.price, 9);
    body += &num(u64::from(line.quantity.raw), 5);
    body.push(if line.quantity.divisible { '0' } else { '1' });
    body.push(line.reserved);
    for slot in TaxGroup::ALL {
        match line.tax_params.iter().find(|p| p.slot == slot) {
            None => body += "000000",
            Some(param) => {
                body.push(letter(param.letter));
                body.push(match param.kind {
                    TaxKind::Included => '0',
                    TaxKind::OverlaidAdded => '1',
                    TaxKind::OverlaidSubtracted => '2',
                });
                body += &num(u64::from(param.rate), 4);
            }
        }
    }
    let thousands = usize::try_from(line.article / 1000).unwrap();
    body.push(ARTICLE_THOUSANDS.chars().nth(thousands).unwrap());
    body += &num(u64::from(line.article % 1000), 3);
    body += &enc_line_adjustment(line.adjustment.as_ref());
    body += &tail;
    body
}

/// `ACLD`: each stamp is appended as (2-digit length, text); once the
/// frame holds 200 characters or more it is sent and a new one started;
/// the rest goes in a last frame.
fn enc_stamps(frames: &mut Vec<RawFrame>, stamps: &mut [ExciseStamp]) {
    let pieces: Vec<String> = stamps.iter().map(|s| prefixed(&s.text)).collect();
    let mut body = String::new();
    let mut first = 0;
    for (i, piece) in pieces.iter().enumerate() {
        body += piece;
        if chars(&body) >= 200 {
            for stamp in &mut stamps[first..=i] {
                stamp.frame_index = frames.len();
            }
            frames.push(raw("ACLD", std::mem::take(&mut body)));
            first = i + 1;
        }
    }
    if !body.is_empty() {
        for stamp in &mut stamps[first..] {
            stamp.frame_index = frames.len();
        }
        frames.push(raw("ACLD", body));
    }
}

/// The modifiers in the library's order (`NLPR`, `ACLD`…, `FINF`, `TGCD`),
/// then the line itself.
fn enc_line(frames: &mut Vec<RawFrame>, line: &mut Line) {
    if let Some(order) = &mut line.calc_order {
        order.frame_index = frames.len();
        let body = format!("{}{}", letter(order.first), letter(order.second));
        frames.push(raw("NLPR", body));
    }
    enc_stamps(frames, &mut line.excise_stamps);
    if let Some(long_name) = &line.long_name {
        frames.push(raw("FINF", long_name.clone()));
    }
    if let Some(barcode) = &line.barcode {
        frames.push(raw("TGCD", barcode.clone()));
    }
    line.frame_index = frames.len();
    let (opcode, body) = match (line.format, line.direction) {
        (LineFormat::Mode2, ReceiptDirection::Sale) => ("FICD", enc_mode2(line)),
        (LineFormat::Mode2, ReceiptDirection::Return) => ("BFCD", enc_mode2(line)),
        (LineFormat::Mode0, ReceiptDirection::Sale) => ("FISC", enc_mode0(line)),
        (LineFormat::Mode0, ReceiptDirection::Return) => ("BFIS", enc_mode0(line)),
    };
    frames.push(raw(opcode, body));
}

/// `PSDt`: number 1, form 2, seven length-prefixed fields, fee 10, two
/// signature digits.
fn enc_slip(slip: &CardSlip) -> String {
    [
        num(u64::from(slip.number), 1),
        num(u64::from(slip.payment_form), 2),
        prefixed(&slip.merchant_id),
        prefixed(&slip.terminal_id),
        prefixed(&slip.operation_type),
        prefixed(&slip.pan),
        prefixed(&slip.approval_code),
        prefixed(&slip.payment_system),
        prefixed(&slip.transaction_code),
        num(slip.fee, 10),
        num(u64::from(slip.cashier_signature), 1),
        num(u64::from(slip.cardholder_signature), 1),
        slip.rest.clone(),
    ]
    .concat()
}

/// `CSHG`: amount 9, fee 9, six length-prefixed fields, two signature
/// digits, the constant tail.
fn enc_cash(cash: &CashWithdrawal) -> String {
    [
        num(cash.amount, 9),
        num(cash.fee, 9),
        prefixed(&cash.acquirer),
        prefixed(&cash.terminal_id),
        prefixed(&cash.card_number),
        prefixed(&cash.payment_system),
        prefixed(&cash.auth_code),
        prefixed(&cash.rrn),
        num(u64::from(cash.cashier_signature), 1),
        num(u64::from(cash.cardholder_signature), 1),
        cash.rest.clone(),
    ]
    .concat()
}

/// `COMP`: sale 10, return 10, forms 3, 2, 1, 0 at 10 each, RRN raw.
/// `comp`: sale 10, return 10, (form 2 + amount 10)…, then `TR` + RRN.
fn enc_close(close: &Close) -> (&'static str, String) {
    let mut body = format!(
        "{}{}",
        num(close.sale_total, 10),
        num(close.return_total, 10)
    );
    match close.command {
        CloseCommand::Comp => {
            for form in [3, 2, 1, 0] {
                let amount = close
                    .payments
                    .iter()
                    .find(|p| p.form == form)
                    .map_or(0, |p| p.amount);
                body += &num(amount, 10);
            }
            body += close.rrn.as_deref().unwrap_or("");
            ("COMP", body)
        }
        CloseCommand::Extended => {
            for payment in &close.payments {
                body += &num(u64::from(payment.form), 2);
                body += &num(payment.amount, 10);
            }
            if let Some(rrn) = &close.rrn {
                body += "TR";
                body += &prefixed(rrn);
            }
            ("comp", body)
        }
    }
}

/// One step of a receipt as the library would send it.
#[allow(clippy::large_enum_variant)]
enum Ev {
    Bchn(String),
    Prep(String),
    Line(Line),
    GroupOpen(String),
    GroupClose(String, String),
    Adjustment(ReceiptAdjustment),
    Slip(CardSlip),
    Cash(CashWithdrawal),
    Fopl(Vec<u8>),
    Close(Close),
    Cancel,
    Other(String, String),
}

/// The frames for `events` and, alongside, the receipt the parser must
/// return for them (frame indices filled in as frames are emitted).
#[allow(clippy::too_many_lines)]
fn encode(events: Vec<Ev>) -> (Vec<RawFrame>, Receipt) {
    let mut frames: Vec<RawFrame> = Vec::new();
    let mut want = Receipt::default();
    let mut open_group = None;
    for event in events {
        match event {
            Ev::Bchn(reference) => {
                frames.push(raw("BCHN", reference.clone()));
                want.return_refs.push(reference);
            }
            Ev::Prep(department) => {
                frames.push(raw("PREP", department.clone()));
                want.department = Some(department);
            }
            Ev::Line(mut line) => {
                enc_line(&mut frames, &mut line);
                line.goods_group = open_group;
                want.lines.push(line);
            }
            Ev::GroupOpen(name) => {
                open_group = Some(want.goods_groups.len());
                want.goods_groups.push(GoodsGroup {
                    frame_index: frames.len(),
                    name: name.clone(),
                    closed_by: None,
                    discount_total_name: String::new(),
                    markup_total_name: String::new(),
                });
                frames.push(raw("GRBG", name));
            }
            Ev::GroupClose(discount, markup) => {
                let group = &mut want.goods_groups[open_group.take().unwrap()];
                group.closed_by = Some(frames.len());
                frames.push(raw("GREN", format!("{}{markup}", pad(&discount, 22))));
                group.discount_total_name = discount;
                group.markup_total_name = markup;
            }
            Ev::Adjustment(mut adjustment) => {
                adjustment.frame_index = frames.len();
                let body = format!(
                    "{}{}{}",
                    num(adjustment.amount, 9),
                    two_letters(&adjustment.taxes),
                    adjustment.description
                );
                frames.push(raw(&adjustment.opcode, body));
                want.adjustments.push(adjustment);
            }
            Ev::Slip(mut slip) => {
                slip.frame_index = frames.len();
                frames.push(raw("PSDt", enc_slip(&slip)));
                want.slips.push(slip);
            }
            Ev::Cash(mut cash) => {
                cash.frame_index = frames.len();
                frames.push(raw("CSHG", enc_cash(&cash)));
                want.cash_withdrawals.push(cash);
            }
            Ev::Fopl(ids) => {
                let body: String = ids.iter().map(|id| num(u64::from(*id), 2)).collect();
                frames.push(raw("FOPL", body));
                want.payment_ids = Some(ids);
            }
            Ev::Close(mut close) => {
                close.frame_index = frames.len();
                let (opcode, body) = enc_close(&close);
                frames.push(raw(opcode, body));
                want.close = Some(close);
            }
            Ev::Cancel => {
                frames.push(raw("CANC", ""));
                want.cancelled = true;
            }
            Ev::Other(opcode, body) => {
                want.other.push(OtherFrame {
                    frame_index: frames.len(),
                    opcode: opcode.clone(),
                    body: body.clone(),
                });
                frames.push(raw(&opcode, body));
            }
        }
    }
    (frames, want)
}

fn round_trip(events: Vec<Ev>) -> (Vec<RawFrame>, Receipt) {
    let (frames, want) = encode(events);
    let got = parse_receipt(&frames).unwrap_or_else(|e| panic!("{e}\n{frames:#?}"));
    assert_eq!(got, want);
    (frames, got)
}

fn assert_clean(receipt: &Receipt) {
    let issues = receipt.check();
    assert!(issues.is_empty(), "{issues:?}");
}

fn opcodes(frames: &[RawFrame]) -> Vec<&str> {
    frames.iter().map(|f| f.opcode.as_str()).collect()
}

// ── Model helpers (arithmetic worked out here, not taken from the crate) ─

/// Thousandths × kopecks, a half rounded up (all values are non-negative);
/// a zero quantity is one unit.
fn expected_sum(raw_quantity: u32, divisible: bool, price: u64) -> u64 {
    let thousandths = match (raw_quantity, divisible) {
        (0, _) => 1000,
        (n, true) => u64::from(n),
        (n, false) => u64::from(n) * 1000,
    };
    let product = thousandths * price;
    product / 1000 + u64::from(product % 1000 >= 500)
}

fn line_net(line: &Line) -> i128 {
    let sum = i128::from(line.sum);
    match &line.adjustment {
        None => sum,
        Some(a) => match a.kind {
            DiscountDirection::Discount => sum - i128::from(a.amount),
            DiscountDirection::Markup => sum + i128::from(a.amount),
        },
    }
}

fn sale_line(name: &str, price: u64, raw_quantity: u32, divisible: bool) -> Line {
    Line {
        frame_index: 0,
        format: LineFormat::Mode2,
        direction: ReceiptDirection::Sale,
        name: name.to_string(),
        uktzed: None,
        goods_name: name.to_string(),
        sum: expected_sum(raw_quantity, divisible, price),
        price,
        quantity: Quantity {
            raw: raw_quantity,
            divisible,
        },
        reserved: '0',
        taxes: vec![TaxLetter::Group(TaxGroup::A)],
        tax_params: Vec::new(),
        calc_order: None,
        article: 1,
        adjustment: None,
        barcode: None,
        long_name: None,
        excise_stamps: Vec::new(),
        goods_group: None,
    }
}

fn return_line(name: &str, price: u64, raw_quantity: u32, divisible: bool) -> Line {
    let mut line = sale_line(name, price, raw_quantity, divisible);
    line.direction = ReceiptDirection::Return;
    line
}

fn with_uktzed(mut line: Line, code: &str, goods: &str) -> Line {
    line.name = format!("{code}#{goods}");
    line.uktzed = Some(code.to_string());
    line.goods_name = goods.to_string();
    line
}

fn mode0(mut line: Line, params: &[(TaxGroup, TaxKind, u16)]) -> Line {
    line.format = LineFormat::Mode0;
    line.tax_params = params
        .iter()
        .map(|&(slot, kind, rate)| TaxParam {
            slot,
            letter: TaxLetter::Group(slot),
            kind,
            rate,
        })
        .collect();
    line.taxes = line.tax_params.iter().map(|p| p.letter).collect();
    line
}

fn stamps(texts: &[&str]) -> Vec<ExciseStamp> {
    texts
        .iter()
        .map(|text| ExciseStamp {
            frame_index: 0,
            declared_len: chars(text),
            text: (*text).to_string(),
        })
        .collect()
}

fn groups(letters: &[TaxGroup]) -> Vec<TaxLetter> {
    letters.iter().map(|g| TaxLetter::Group(*g)).collect()
}

fn adjustment(
    opcode: &str,
    kind: AdjustmentKind,
    negative: bool,
    direction: ReceiptDirection,
    amount: u64,
    taxes: &[TaxGroup],
) -> ReceiptAdjustment {
    ReceiptAdjustment {
        frame_index: 0,
        opcode: opcode.to_string(),
        kind,
        negative,
        direction,
        amount,
        taxes: groups(taxes),
        description: format!("{opcode} опис"),
    }
}

fn payments(pairs: &[(u8, u64)]) -> Vec<Payment> {
    pairs
        .iter()
        .map(|&(form, amount)| Payment {
            form,
            amount,
            extended_id: None,
        })
        .collect()
}

fn comp(sale_total: u64, return_total: u64, pairs: &[(u8, u64)]) -> Close {
    Close {
        frame_index: 0,
        command: CloseCommand::Comp,
        sale_total,
        return_total,
        payments: payments(pairs),
        rrn: None,
    }
}

fn comp_extended(sale_total: u64, return_total: u64, pairs: &[(u8, u64)]) -> Close {
    Close {
        command: CloseCommand::Extended,
        ..comp(sale_total, return_total, pairs)
    }
}

fn total(lines: &[&Line]) -> u64 {
    u64::try_from(lines.iter().map(|l| line_net(l)).sum::<i128>()).unwrap()
}

// ── Round trips ──────────────────────────────────────────────────────────

#[test]
fn rt_minimal_sale_paid_in_cash_with_change() {
    let line = sale_line("Хліб", 2550, 1, false);
    let (frames, got) = round_trip(vec![
        Ev::Prep("1".to_string()),
        Ev::Line(line),
        Ev::Close(comp(2550, 0, &[(0, 3000)])),
    ]);
    assert_eq!(opcodes(&frames), ["PREP", "FICD", "COMP"]);
    assert_eq!(got.department.as_deref(), Some("1"));
    assert_clean(&got);
}

#[test]
fn rt_line_with_every_optional_part_and_a_goods_group() {
    let mut beer = with_uktzed(
        sale_line("", 4599, 2, false),
        "2203000000",
        "Пиво світле 0,5 л",
    );
    beer.taxes = groups(&[TaxGroup::A, TaxGroup::G]);
    beer.calc_order = Some(CalcOrder {
        frame_index: 0,
        first: TaxLetter::Group(TaxGroup::G),
        second: TaxLetter::Group(TaxGroup::A),
    });
    beer.excise_stamps = stamps(&["AAAB123456", "AAAB123457"]);
    beer.long_name = Some("Пиво світле фільтроване пастеризоване, пляшка 0,5 л".to_string());
    beer.barcode = Some("4820000000017".to_string());
    beer.adjustment = Some(LineAdjustment {
        kind: DiscountDirection::Discount,
        name: "Акція".to_string(),
        amount: 500,
    });
    beer.article = 123_456_789;
    let mut chips = sale_line("Чипси", 3500, 1, false);
    chips.taxes = Vec::new();
    chips.adjustment = Some(LineAdjustment {
        kind: DiscountDirection::Markup,
        name: "Сервіс".to_string(),
        amount: 100,
    });
    let apples = sale_line("Яблука", 3200, 1250, true);
    let due = total(&[&beer, &chips, &apples]) - 1000;
    let card = 10_000;
    let (frames, got) = round_trip(vec![
        Ev::Prep("Каса 1".to_string()),
        Ev::GroupOpen("Напої".to_string()),
        Ev::Line(beer),
        Ev::Line(chips),
        Ev::GroupClose("Знижки напої".to_string(), "Надбавки напої".to_string()),
        Ev::Line(apples),
        Ev::Adjustment(adjustment(
            "mDIS",
            AdjustmentKind::Discount,
            true,
            ReceiptDirection::Sale,
            1000,
            &[TaxGroup::A],
        )),
        Ev::Close(comp(due, 0, &[(0, due - card + 702), (2, card)])),
    ]);
    assert_eq!(
        opcodes(&frames),
        [
            "PREP", "GRBG", "NLPR", "ACLD", "FINF", "TGCD", "FICD", "FICD", "GREN", "FICD", "mDIS",
            "COMP"
        ]
    );
    let membership: Vec<Option<usize>> = got.lines.iter().map(|l| l.goods_group).collect();
    assert_eq!(membership, [Some(0), Some(0), None]);
    assert_eq!(got.goods_groups[0].closed_by, Some(8));
    assert_eq!(got.lines[0].uktzed.as_deref(), Some("2203000000"));
    assert_eq!(got.lines[2].quantity.thousandths(), 1250);
    assert_clean(&got);
}

#[test]
fn rt_excise_two_taxes_nlpr_stamps_over_two_acld_frames_uktzed_and_barcode() {
    let stamp_texts: Vec<String> = (1..=4)
        .map(|n| format!("ПМ{}", n.to_string().repeat(68)))
        .collect();
    let stamp_refs: Vec<&str> = stamp_texts.iter().map(String::as_str).collect();
    let mut cigarettes = with_uktzed(
        sale_line("", 9_000, 4, false),
        "2402209000",
        "Цигарки з фільтром",
    );
    cigarettes.taxes = groups(&[TaxGroup::A, TaxGroup::G]);
    cigarettes.calc_order = Some(CalcOrder {
        frame_index: 0,
        first: TaxLetter::Group(TaxGroup::G),
        second: TaxLetter::Group(TaxGroup::A),
    });
    cigarettes.excise_stamps = stamps(&stamp_refs);
    cigarettes.barcode = Some("4820000123456".to_string());
    let due = total(&[&cigarettes]);
    let (frames, got) = round_trip(vec![
        Ev::Prep("1".to_string()),
        Ev::Line(cigarettes),
        Ev::Close(comp(due, 0, &[(0, due)])),
    ]);
    assert_eq!(
        opcodes(&frames),
        ["PREP", "NLPR", "ACLD", "ACLD", "TGCD", "FICD", "COMP"]
    );
    let line = &got.lines[0];
    let stamp_frames: Vec<usize> = line.excise_stamps.iter().map(|s| s.frame_index).collect();
    assert_eq!(stamp_frames, [2, 2, 2, 3]);
    assert_eq!(line.excise_stamps[3].text, stamp_texts[3]);
    assert_eq!(line.taxes, groups(&[TaxGroup::A, TaxGroup::G]));
    assert_eq!(line.calc_order.map(|o| o.frame_index), Some(1));
    assert_eq!(line.goods_name, "Цигарки з фільтром");
    assert_eq!(line.barcode.as_deref(), Some("4820000123456"));
    assert_clean(&got);
}

#[test]
fn rt_return_receipt_with_bchn() {
    let beer = return_line("Пиво", 4599, 2, false);
    let chips = return_line("Чипси", 3500, 1, false);
    let due = total(&[&beer, &chips]) - 198;
    let (frames, got) = round_trip(vec![
        Ev::Bchn("4000123456".to_string()),
        Ev::Prep("1".to_string()),
        Ev::Line(beer),
        Ev::Line(chips),
        Ev::Adjustment(adjustment(
            "mDIS",
            AdjustmentKind::Discount,
            true,
            ReceiptDirection::Return,
            198,
            &[],
        )),
        Ev::Close(comp(0, due, &[(0, due)])),
    ]);
    assert_eq!(
        opcodes(&frames),
        ["BCHN", "PREP", "BFCD", "BFCD", "mDIS", "COMP"]
    );
    assert_eq!(got.return_refs, ["4000123456"]);
    assert_eq!(got.computed_totals().returns, i128::from(due));
    assert_clean(&got);
}

#[test]
fn rt_adjustment_direction_follows_the_last_line_or_bchn() {
    let sert = |direction| {
        adjustment(
            "SERT",
            AdjustmentKind::GiftCertificate,
            false,
            direction,
            100,
            &[],
        )
    };
    round_trip(vec![Ev::Adjustment(sert(ReceiptDirection::Sale))]);
    round_trip(vec![
        Ev::Bchn("77".to_string()),
        Ev::Adjustment(sert(ReceiptDirection::Return)),
    ]);
    round_trip(vec![
        Ev::Bchn("77".to_string()),
        Ev::Line(sale_line("Хліб", 2500, 1, false)),
        Ev::Adjustment(sert(ReceiptDirection::Sale)),
        Ev::Line(return_line("Хліб", 2500, 1, false)),
        Ev::Adjustment(sert(ReceiptDirection::Return)),
    ]);
}

#[test]
fn rt_mixed_payments_in_comp_with_rrn() {
    let line = sale_line("Кава", 12_000, 3, false);
    let mut close = comp(
        36_000,
        0,
        &[(0, 6_000), (1, 10_000), (2, 15_000), (3, 5_000)],
    );
    close.rrn = Some("123456789012".to_string());
    let (frames, got) = round_trip(vec![Ev::Line(line), Ev::Close(close)]);
    assert_eq!(chars(&frames[1].body), 60 + 12);
    let forms: Vec<u8> = got
        .close
        .as_ref()
        .unwrap()
        .payments
        .iter()
        .map(|p| p.form)
        .collect();
    assert_eq!(forms, [0, 1, 2, 3]);
    assert_clean(&got);
}

#[test]
fn rt_extended_comp_with_fopl_ids() {
    let line = sale_line("Бензин А-95", 5_499, 40_000, true);
    let due = total(&[&line]);
    let mut close = comp_extended(due, 0, &[(0, 1_000), (2, 1_000), (7, due - 2_000)]);
    close.payments[1].extended_id = Some(5);
    close.payments[2].extended_id = Some(12);
    close.rrn = Some("RRN-000042".to_string());
    let (frames, got) = round_trip(vec![
        Ev::Line(line),
        Ev::Fopl(vec![0, 0, 5, 0, 0, 0, 0, 12]),
        Ev::Close(close),
    ]);
    assert_eq!(opcodes(&frames), ["FICD", "FOPL", "comp"]);
    assert!(frames[2].body.ends_with("TR10RRN-000042"));
    assert_clean(&got);
}

#[test]
fn rt_mode0_sale_and_return_lines() {
    let cigarettes = mode0(
        with_uktzed(
            sale_line("", 9_000, 2, false),
            "4813201200",
            "Цигарки Прилуки",
        ),
        &[
            (TaxGroup::A, TaxKind::Included, 2000),
            (TaxGroup::G, TaxKind::Included, 500),
        ],
    );
    let mut cheese = mode0(
        return_line("Сир твердий", 25_000, 350, true),
        &[(TaxGroup::B, TaxKind::OverlaidAdded, 700)],
    );
    cheese.article = 35_999;
    let mut sugar = mode0(sale_line("Цукор", 3_000, 0, false), &[]);
    sugar.article = 12_345;
    let sale = total(&[&cigarettes, &sugar]);
    let returns = total(&[&cheese]);
    let (frames, got) = round_trip(vec![
        Ev::Line(cigarettes),
        Ev::Line(cheese),
        Ev::Line(sugar),
        Ev::Close(comp(sale, returns, &[(0, sale - returns)])),
    ]);
    assert_eq!(opcodes(&frames), ["FISC", "BFIS", "FISC", "COMP"]);
    assert_eq!(
        frames[1].body.chars().skip(85).take(4).collect::<String>(),
        "Z999"
    );
    assert_eq!(
        frames[2].body.chars().skip(85).take(4).collect::<String>(),
        "C345"
    );
    assert_eq!(got.lines[0].goods_name, "Цигарки Прилуки");
    assert!(got.lines[2].quantity.is_implicit_one());
    assert_clean(&got);
}

#[test]
fn rt_every_receipt_adjustment_kind() {
    let line = sale_line("Товар", 100_000, 1, false);
    let kinds = [
        ("mDIS", AdjustmentKind::Discount, true),
        ("SERT", AdjustmentKind::GiftCertificate, false),
        ("mSRT", AdjustmentKind::GiftCertificate, true),
        ("BONS", AdjustmentKind::Bonus, false),
        ("mBNS", AdjustmentKind::Bonus, true),
        ("CLCR", AdjustmentKind::ClubCard, false),
        ("mCLC", AdjustmentKind::ClubCard, true),
        ("AVNS", AdjustmentKind::Advance, false),
        ("mAVN", AdjustmentKind::Advance, true),
        ("BAAR", AdjustmentKind::GoodsReceived, true),
        ("BAAV", AdjustmentKind::AdvanceRefund, false),
    ];
    let mut events = vec![Ev::Line(line)];
    let mut due: i128 = 100_000;
    for (n, (opcode, kind, negative)) in (1u64..).zip(kinds) {
        let taxes: &[TaxGroup] = match n % 3 {
            0 => &[],
            1 => &[TaxGroup::A],
            _ => &[TaxGroup::B, TaxGroup::Z],
        };
        let amount = 100 * n;
        due += if negative {
            -i128::from(amount)
        } else {
            i128::from(amount)
        };
        events.push(Ev::Adjustment(adjustment(
            opcode,
            kind,
            negative,
            ReceiptDirection::Sale,
            amount,
            taxes,
        )));
    }
    let due = u64::try_from(due).unwrap();
    events.push(Ev::Close(comp(due, 0, &[(0, due)])));
    let (_, got) = round_trip(events);
    assert_eq!(got.adjustments.len(), 11);
    assert_clean(&got);
}

fn slip(number: u8, payment_form: u8) -> CardSlip {
    CardSlip {
        frame_index: 0,
        number,
        payment_form,
        merchant_id: "M0042".to_string(),
        terminal_id: "T7".to_string(),
        operation_type: "Оплата".to_string(),
        pan: "4111********1111".to_string(),
        approval_code: "A1B2C3".to_string(),
        payment_system: "VISA".to_string(),
        transaction_code: String::new(),
        fee: 150,
        cashier_signature: 0,
        cardholder_signature: 1,
        rest: String::new(),
    }
}

#[test]
fn rt_card_slips_and_the_support_probe() {
    let line = sale_line("Кава", 12_000, 1, false);
    let (_, got) = round_trip(vec![
        Ev::Other("PSDt".to_string(), String::new()),
        Ev::Line(line),
        Ev::Slip(slip(1, 2)),
        Ev::Slip(slip(2, 2)),
        Ev::Close(comp(12_000, 0, &[(2, 12_000)])),
    ]);
    assert_eq!(got.slips.len(), 2);
    assert_clean(&got);
}

#[test]
fn rt_cash_withdrawal() {
    let cash = CashWithdrawal {
        frame_index: 0,
        amount: 50_000,
        fee: 500,
        acquirer: "ПриватБанк".to_string(),
        terminal_id: "T0001".to_string(),
        card_number: "5168********2222".to_string(),
        payment_system: "MC".to_string(),
        auth_code: "AUTH77".to_string(),
        rrn: "123456789012".to_string(),
        cashier_signature: 1,
        cardholder_signature: 1,
        rest: "0000".to_string(),
    };
    let (frames, got) = round_trip(vec![Ev::Prep(String::new()), Ev::Cash(cash)]);
    assert!(frames[1].body.ends_with("110000"));
    assert_eq!(got.department.as_deref(), Some(""));
}

#[test]
fn rt_cancelled_receipts() {
    let (_, aborted) = round_trip(vec![
        Ev::Line(sale_line("Хліб", 2500, 1, false)),
        Ev::Cancel,
    ]);
    assert!(aborted.cancelled);
    assert_clean(&aborted);
    // A close that failed, then the receipt aborted.
    let (_, failed_then_aborted) = round_trip(vec![
        Ev::Line(sale_line("Хліб", 2500, 1, false)),
        Ev::Close(comp(2500, 0, &[(0, 2500)])),
        Ev::Cancel,
    ]);
    assert!(failed_then_aborted.cancelled);
    assert!(failed_then_aborted.close.is_some());
}

#[test]
fn rt_recorded_and_ignored_frames() {
    let (_, got) = round_trip(vec![
        Ev::Other("CTXT".to_string(), String::new()),
        Ev::Other("TEXT".to_string(), "100Дякуємо!".to_string()),
        Ev::Other("SZKR".to_string(), "1".to_string()),
        Ev::Other("PCOD".to_string(), "10E4820000000017".to_string()),
        Ev::Other("GCPR".to_string(), "100".to_string()),
        Ev::Other("CVAL".to_string(), "x".to_string()),
        Ev::Other("ARFI".to_string(), "anything".to_string()),
        Ev::Other("GREN".to_string(), "no group is open".to_string()),
        Ev::Other("XYZW".to_string(), "unknown".to_string()),
        Ev::Line(sale_line("Хліб", 2500, 1, false)),
        Ev::Close(comp(2500, 0, &[(0, 2500)])),
    ]);
    assert_eq!(got.other.len(), 9);
    assert_clean(&got);
}

// ── Characters, names, UKTZED ────────────────────────────────────────────

#[test]
fn cyrillic_at_field_boundaries_counts_characters_not_bytes() {
    // Mode 2: `Ґ` is the 24th (last) head character, `Є` the first tail one.
    let name = format!("{}ҐЄ", "Ї".repeat(23));
    let mut long = sale_line(&name, 1234, 1, false);
    long.taxes = groups(&[TaxGroup::V, TaxGroup::Z]);
    long.adjustment = Some(LineAdjustment {
        kind: DiscountDirection::Discount,
        name: "Знижка клієнт".to_string(),
        amount: 34,
    });
    // Mode 2: exactly 24 Cyrillic characters, no tail.
    let exact = sale_line(&"Ж".repeat(24), 100, 1, false);
    // Mode 0: 12 Cyrillic characters in the head, then a tail.
    let short = mode0(
        sale_line(&format!("{}ЄЇ", "Ґ".repeat(12)), 100, 1, false),
        &[(TaxGroup::Zh, TaxKind::Included, 0)],
    );
    let due = total(&[&long, &exact, &short]);
    let (frames, got) = round_trip(vec![
        Ev::Line(long),
        Ev::Line(exact),
        Ev::Line(short),
        Ev::Close(comp(due, 0, &[(0, due)])),
    ]);
    let body = &frames[0].body;
    assert!(body.len() > chars(body), "the body is not plain ASCII");
    assert_eq!(body.chars().nth(23), Some('Ґ'));
    assert_eq!(body.chars().nth(24), Some('0')); // the sum starts at 24
    assert_eq!(body.chars().nth(84), Some('Є'));
    assert_eq!(got.lines[0].name, name);
    assert_eq!(
        got.lines[0].adjustment.as_ref().unwrap().name,
        "Знижка клієнт"
    );
    assert_eq!(got.lines[1].name, "Ж".repeat(24));
    assert_eq!(got.lines[2].name, format!("{}ЄЇ", "Ґ".repeat(12)));
    assert_clean(&got);
}

fn parsed_name(name: &str) -> Line {
    let line = sale_line(name, 100, 1, false);
    let receipt = parse_receipt(&[raw("FICD", enc_mode2(&line))]).unwrap();
    receipt.lines[0].clone()
}

#[test]
fn name_head_padding_is_dropped_only_without_a_tail() {
    let space_at_head_end = format!("{} Ю", "Ж".repeat(23));
    let tail_with_spaces = format!("{}ab  ", "Ж".repeat(24));
    for (sent, rebuilt) in [
        ("Сік", "Сік"),
        ("  Сік", "  Сік"),
        // Trailing spaces of a name that fits the head are lost: the
        // device cannot tell them from the padding either.
        ("Сік  ", "Сік"),
        ("", ""),
        (space_at_head_end.as_str(), space_at_head_end.as_str()),
        (tail_with_spaces.as_str(), tail_with_spaces.as_str()),
    ] {
        assert_eq!(parsed_name(sent).name, rebuilt, "sent {sent:?}");
    }
}

#[test]
fn uktzed_prefix_is_exactly_ten_digits_and_a_hash_at_the_start() {
    for (name, uktzed, goods) in [
        ("Пиво світле", None, "Пиво світле"),
        ("1234567890#Пиво", Some("1234567890"), "Пиво"),
        ("1234567890#", Some("1234567890"), ""),
        ("1234567890#Пиво#2", Some("1234567890"), "Пиво#2"),
        ("Пиво #1234567890", None, "Пиво #1234567890"),
        ("12345A7890#Пиво", None, "12345A7890#Пиво"),
        ("123456789#Пиво", None, "123456789#Пиво"),
        ("12345678901#Пиво", None, "12345678901#Пиво"),
        (" 1234567890#Пиво", None, " 1234567890#Пиво"),
        (
            "１２３４５６７８９０#Пиво",
            None,
            "１２３４５６７８９０#Пиво",
        ),
    ] {
        let line = parsed_name(name);
        assert_eq!(line.name, name, "{name:?}");
        assert_eq!(line.uktzed.as_deref(), uktzed, "{name:?}");
        assert_eq!(line.goods_name, goods, "{name:?}");
    }
}

#[test]
fn a_shorter_uktzed_prefix_of_a_line_is_4_6_or_8_digits() {
    for (name, uktzed, goods) in [
        ("2204#Вино", Some("2204"), "Вино"),
        ("220421#Вино", Some("220421"), "Вино"),
        ("22042106#Вино", Some("22042106"), "Вино"),
        // The name runs past the 24-character head.
        (
            "2204#Вино червоне сухе Одеса 0.75",
            Some("2204"),
            "Вино червоне сухе Одеса 0.75",
        ),
        ("220#Вино", None, "220#Вино"),
        ("22042#Вино", None, "22042#Вино"),
        ("2204210#Вино", None, "2204210#Вино"),
        ("220421060#Вино", None, "220421060#Вино"),
        ("22042106000#Вино", None, "22042106000#Вино"),
        ("2204 #Вино", None, "2204 #Вино"),
    ] {
        let line = parsed_name(name);
        assert_eq!(line.name, name, "{name:?}");
        assert_eq!(line.uktzed.as_deref(), uktzed, "{name:?}");
        assert_eq!(line.goods_name, goods, "{name:?}");
    }
}

#[test]
fn tax_letters_are_the_cp866_bytes_0x80_to_0x87() {
    let decoded: Vec<Option<TaxGroup>> =
        cp866::decode(&[0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87])
            .chars()
            .map(TaxGroup::from_letter)
            .collect();
    let expected: Vec<Option<TaxGroup>> = TaxGroup::ALL.into_iter().map(Some).collect();
    assert_eq!(decoded, expected);
    for (group, wire) in TaxGroup::ALL.into_iter().zip(LETTERS) {
        assert_eq!(group.letter(), wire);
    }
}

// ── Parse errors ─────────────────────────────────────────────────────────

fn cut(body: &str, len: usize) -> String {
    body.chars().take(len).collect()
}

fn put(body: &str, at: usize, with: char) -> String {
    body.chars()
        .enumerate()
        .map(|(i, c)| if i == at { with } else { c })
        .collect()
}

fn slice(body: &str, at: usize, len: usize) -> String {
    body.chars().skip(at).take(len).collect()
}

fn ficd_body() -> String {
    enc_mode2(&sale_line("Хліб", 2500, 1, false))
}

fn fisc_body() -> String {
    enc_mode0(&mode0(
        sale_line("Цигарки", 9_000, 1, false),
        &[(TaxGroup::A, TaxKind::Included, 2000)],
    ))
}

fn comp_body(sale: u64, cash: u64) -> String {
    enc_close(&comp(sale, 0, &[(0, cash)])).1
}

fn truncated(offset: usize, width: usize, available: usize) -> ParseErrorKind {
    ParseErrorKind::Truncated {
        offset,
        width,
        available,
    }
}

fn not_digits(offset: usize, width: usize, found: &str) -> ParseErrorKind {
    ParseErrorKind::NotDigits {
        offset,
        width,
        found: found.to_string(),
    }
}

fn bad_value(offset: usize, found: &str) -> ParseErrorKind {
    ParseErrorKind::BadValue {
        offset,
        found: found.to_string(),
    }
}

fn trailing(offset: usize, found: &str) -> ParseErrorKind {
    ParseErrorKind::TrailingData {
        offset,
        found: found.to_string(),
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn every_parse_error_names_the_frame_and_the_field() {
    let ficd = ficd_body();
    let fisc = fisc_body();
    let totals = format!("{}{}", num(1000, 10), num(0, 10));
    let with_space_in_price = put(&ficd, 33, ' ');
    let with_letter_in_article = put(&ficd, 52, 'X');
    let with_letter_in_rate = put(&fisc, 40, 'x');
    let other_close = comp_body(2600, 2600);
    let extended_close = enc_close(&comp_extended(2500, 0, &[(0, 2500)])).1;
    let cases: Vec<(Vec<RawFrame>, usize, &str, &str, ParseErrorKind)> = vec![
        (vec![], 0, "", "frames", ParseErrorKind::NoFrames),
        // Lines, mode 2.
        (
            vec![raw("FICD", "")],
            0,
            "FICD",
            "name_head",
            truncated(0, 24, 0),
        ),
        (
            vec![raw("FICD", cut(&ficd, 30))],
            0,
            "FICD",
            "sum",
            truncated(24, 9, 30),
        ),
        (
            vec![raw("BFCD", cut(&ficd, 80))],
            0,
            "BFCD",
            "discount_amount",
            truncated(75, 9, 80),
        ),
        (
            vec![raw("FICD", with_space_in_price.clone())],
            0,
            "FICD",
            "price",
            not_digits(33, 9, &slice(&with_space_in_price, 33, 9)),
        ),
        (
            vec![raw("FICD", put(&ficd, 48, '2'))],
            0,
            "FICD",
            "indivisible",
            bad_value(48, "2"),
        ),
        (
            vec![raw("FICD", with_letter_in_article.clone())],
            0,
            "FICD",
            "article",
            not_digits(52, 9, &slice(&with_letter_in_article, 52, 9)),
        ),
        (
            vec![raw("FICD", put(&ficd, 61, '*'))],
            0,
            "FICD",
            "discount_kind",
            bad_value(61, "*"),
        ),
        // Lines, mode 0.
        (
            vec![raw("FISC", cut(&fisc, 50))],
            0,
            "FISC",
            "tax_param",
            truncated(49, 6, 50),
        ),
        (
            vec![raw("FISC", put(&fisc, 38, '7'))],
            0,
            "FISC",
            "tax_kind",
            bad_value(38, "7"),
        ),
        (
            vec![raw("BFIS", with_letter_in_rate.clone())],
            0,
            "BFIS",
            "tax_rate",
            not_digits(39, 4, &slice(&with_letter_in_rate, 39, 4)),
        ),
        (
            vec![raw("FISC", put(&fisc, 85, 'c'))],
            0,
            "FISC",
            "article",
            bad_value(85, "c"),
        ),
        // Modifiers.
        (
            vec![raw("NLPR", "А")],
            0,
            "NLPR",
            "tax_2",
            truncated(1, 1, 1),
        ),
        (
            vec![raw("NLPR", "АГБ")],
            0,
            "NLPR",
            "tax_2",
            trailing(2, "Б"),
        ),
        (
            vec![raw("ACLD", "05abcde1")],
            0,
            "ACLD",
            "stamp_length",
            truncated(7, 2, 8),
        ),
        (
            vec![raw("ACLD", "0Xab")],
            0,
            "ACLD",
            "stamp_length",
            not_digits(0, 2, "0X"),
        ),
        // Receipt-level adjustments.
        (
            vec![raw("mDIS", "0000010000")],
            0,
            "mDIS",
            "tax_group_2",
            truncated(10, 1, 10),
        ),
        (
            vec![raw("BONS", "00000-10000")],
            0,
            "BONS",
            "amount",
            not_digits(0, 9, "00000-100"),
        ),
        // Slips, withdrawal, payment ids.
        (
            vec![raw("PSDt", "10205abc")],
            0,
            "PSDt",
            "merchant_id",
            truncated(5, 5, 8),
        ),
        (
            vec![raw("CSHG", "00005000000000x500")],
            0,
            "CSHG",
            "fee",
            not_digits(9, 9, "00000x500"),
        ),
        (
            vec![raw("FOPL", "0102030")],
            0,
            "FOPL",
            "extended_id",
            truncated(6, 2, 7),
        ),
        // Close.
        (
            vec![raw("COMP", format!("-000012345{}", num(0, 50)))],
            0,
            "COMP",
            "sale_total",
            not_digits(0, 10, "-000012345"),
        ),
        (
            vec![raw("COMP", num(0, 55))],
            0,
            "COMP",
            "form_0",
            truncated(50, 10, 55),
        ),
        (
            vec![raw("comp", format!("{totals}TX05abcde"))],
            0,
            "comp",
            "rrn_tag",
            bad_value(20, "TX"),
        ),
        (
            vec![raw("comp", format!("{totals}TR03abcXYZ"))],
            0,
            "comp",
            "rrn",
            trailing(27, "XYZ"),
        ),
        (
            vec![raw("comp", format!("{totals}TR10abc"))],
            0,
            "comp",
            "rrn",
            truncated(24, 10, 27),
        ),
        (
            vec![raw("comp", format!("{totals}0212345"))],
            0,
            "comp",
            "payment_amount",
            truncated(22, 10, 27),
        ),
        // Structure.
        (
            vec![raw("PREP", "1"), raw("PREP", "2")],
            1,
            "PREP",
            "department",
            ParseErrorKind::Duplicate,
        ),
        (
            vec![raw("FOPL", "00050000"), raw("FOPL", "00050000")],
            1,
            "FOPL",
            "payment_ids",
            ParseErrorKind::Duplicate,
        ),
        (
            vec![raw("COMP", comp_body(2500, 2500)), raw("COMP", other_close)],
            1,
            "COMP",
            "close",
            ParseErrorKind::Duplicate,
        ),
        (
            vec![
                raw("COMP", comp_body(2500, 2500)),
                raw("comp", extended_close),
            ],
            1,
            "comp",
            "close",
            ParseErrorKind::Duplicate,
        ),
        (
            vec![
                raw("FICD", ficd.clone()),
                raw("COMP", comp_body(2500, 2500)),
                raw("FICD", ficd.clone()),
            ],
            2,
            "FICD",
            "opcode",
            ParseErrorKind::AfterClose,
        ),
        (
            vec![
                raw("COMP", comp_body(2500, 2500)),
                raw("TGCD", "4820000000017"),
            ],
            1,
            "TGCD",
            "opcode",
            ParseErrorKind::AfterClose,
        ),
    ];
    for (frames, frame_index, opcode, field, kind) in cases {
        let error = parse_receipt(&frames).expect_err("must not parse");
        assert!(!error.to_string().is_empty());
        assert_eq!(
            (
                error.frame_index,
                error.opcode.as_str(),
                error.field,
                &error.kind
            ),
            (frame_index, opcode, field, &kind),
            "{frames:?}"
        );
    }
}

#[test]
fn after_the_close_a_cancel_a_repeat_and_a_probe_are_accepted() {
    let close = comp_body(2500, 2500);
    let got = parse_receipt(&[
        raw("FICD", ficd_body()),
        raw("COMP", close.clone()),
        raw("COMP", close.clone()),
        raw("PSDt", ""),
        raw("CTXT", ""),
        raw("CANC", ""),
    ])
    .unwrap();
    assert!(got.cancelled);
    assert_eq!(got.close.as_ref().map(|c| c.frame_index), Some(1));
    let kept: Vec<(usize, &str)> = got
        .other
        .iter()
        .map(|f| (f.frame_index, f.opcode.as_str()))
        .collect();
    assert_eq!(kept, [(2, "COMP"), (3, "PSDt"), (4, "CTXT")]);
}

// ── Issues reported by `check` ───────────────────────────────────────────

#[test]
fn issue_line_sum_mismatch_and_zero_sum() {
    let mut off = sale_line("Хліб", 2550, 1, false);
    off.sum += 1;
    let free = sale_line("Пакет", 0, 1, false);
    let (_, got) = round_trip(vec![
        Ev::Line(off),
        Ev::Line(free),
        Ev::Close(comp(2551, 0, &[(0, 2551)])),
    ]);
    assert_eq!(
        got.check(),
        [
            Issue::LineSumMismatch {
                frame_index: 0,
                declared: 2551,
                computed: 2550,
            },
            Issue::ZeroLineSum { frame_index: 1 },
        ]
    );
}

#[test]
fn issue_unknown_tax_letters_on_line_nlpr_and_adjustment() {
    let mut line = sale_line("Хліб", 2550, 1, false);
    line.taxes = vec![TaxLetter::Unknown('A')]; // Latin A
    line.calc_order = Some(CalcOrder {
        frame_index: 0,
        first: TaxLetter::Unknown('X'),
        second: TaxLetter::Group(TaxGroup::A),
    });
    let mut discount = adjustment(
        "mDIS",
        AdjustmentKind::Discount,
        true,
        ReceiptDirection::Sale,
        50,
        &[],
    );
    discount.taxes = vec![TaxLetter::Unknown('Q')];
    let (_, got) = round_trip(vec![
        Ev::Line(line),
        Ev::Adjustment(discount),
        Ev::Close(comp(2500, 0, &[(0, 2500)])),
    ]);
    assert_eq!(
        got.check(),
        [
            Issue::UnknownTaxLetter {
                frame_index: 0,
                letter: 'X'
            },
            Issue::UnknownTaxLetter {
                frame_index: 1,
                letter: 'A'
            },
            Issue::UnknownTaxLetter {
                frame_index: 2,
                letter: 'Q'
            },
        ]
    );
}

#[test]
fn issue_mode0_slot_holding_another_letter_and_too_many_groups() {
    let mut line = mode0(
        sale_line("Цукор", 3000, 1, false),
        &[
            (TaxGroup::A, TaxKind::Included, 2000),
            (TaxGroup::V, TaxKind::Included, 700),
            (TaxGroup::G, TaxKind::Included, 500),
        ],
    );
    line.tax_params[0].letter = TaxLetter::Group(TaxGroup::B);
    line.taxes[0] = TaxLetter::Group(TaxGroup::B);
    let (_, got) = round_trip(vec![Ev::Line(line), Ev::Close(comp(3000, 0, &[(0, 3000)]))]);
    assert_eq!(
        got.check(),
        [
            Issue::TaxSlotMismatch {
                frame_index: 0,
                slot: TaxGroup::A,
                letter: 'Б',
            },
            Issue::TooManyTaxGroups {
                frame_index: 0,
                count: 3
            },
        ]
    );
}

#[test]
fn issue_stamp_length_running_past_its_frame() {
    let got = parse_receipt(&[
        raw("ACLD", "03xyz05abc"),
        raw("FICD", ficd_body()),
        raw("COMP", comp_body(2500, 2500)),
    ])
    .unwrap();
    let stamps: Vec<(usize, &str)> = got.lines[0]
        .excise_stamps
        .iter()
        .map(|s| (s.declared_len, s.text.as_str()))
        .collect();
    assert_eq!(stamps, [(3, "xyz"), (5, "abc")]);
    assert_eq!(
        got.check(),
        [Issue::StampOverrun {
            frame_index: 0,
            declared: 5,
            available: 3,
        }]
    );
}

#[test]
fn issue_declared_total_differs_from_the_lines() {
    let (_, got) = round_trip(vec![
        Ev::Line(sale_line("Хліб", 2500, 1, false)),
        Ev::Close(comp(2600, 0, &[(0, 2600)])),
    ]);
    assert_eq!(
        got.check(),
        [Issue::TotalMismatch {
            direction: ReceiptDirection::Sale,
            declared: 2600,
            computed: 2500,
        }]
    );
}

fn issues_for(line: Line, close: Close) -> Vec<Issue> {
    round_trip(vec![Ev::Line(line), Ev::Close(close)]).1.check()
}

#[test]
fn issue_payments_against_the_amount_due() {
    let bread = || sale_line("Хліб", 2500, 1, false);
    assert_eq!(
        issues_for(bread(), comp(2500, 0, &[(0, 2000)])),
        [Issue::PaymentMismatch {
            due: 2500,
            cash: 2000,
            non_cash: 0
        }]
    );
    assert_eq!(
        issues_for(bread(), comp(2500, 0, &[(2, 3000)])),
        [Issue::PaymentMismatch {
            due: 2500,
            cash: 0,
            non_cash: 3000
        }]
    );
    assert_eq!(
        issues_for(bread(), comp(2500, 0, &[])),
        [Issue::NoPayment { due: 2500 }]
    );
    // Cash may exceed: the excess is change.
    assert_eq!(issues_for(bread(), comp(2500, 0, &[(0, 5000)])), []);
    assert_eq!(
        issues_for(bread(), comp(2500, 0, &[(0, 2000), (2, 1000)])),
        []
    );
    // A return refunds exactly.
    assert_eq!(
        issues_for(
            return_line("Хліб", 2500, 1, false),
            comp(0, 2500, &[(1, 2500)])
        ),
        []
    );
}

#[test]
fn issue_payment_form_out_of_range() {
    assert_eq!(
        issues_for(
            sale_line("Хліб", 2500, 1, false),
            comp_extended(2500, 0, &[(25, 2500)])
        ),
        [Issue::PaymentFormOutOfRange {
            frame_index: 1,
            form: 25
        }]
    );
}

#[test]
fn issue_not_closed_unless_cancelled() {
    let (_, open) = round_trip(vec![Ev::Line(sale_line("Хліб", 2500, 1, false))]);
    assert_eq!(open.check(), [Issue::NotClosed]);
}

#[test]
fn issue_modifiers_that_never_reach_a_line() {
    let got = parse_receipt(&[
        raw("TGCD", "4820000000017"),
        raw("FINF", "перша довга назва"),
        raw("FINF", "друга довга назва"),
        raw("FICD", ficd_body()),
        raw("NLPR", "ГА"),
        raw("ACLD", "02ab"),
        raw("COMP", comp_body(2500, 2500)),
    ])
    .unwrap();
    assert_eq!(got.lines[0].long_name.as_deref(), Some("друга довга назва"));
    assert_eq!(got.lines[0].barcode.as_deref(), Some("4820000000017"));
    assert_eq!(
        got.check(),
        [
            Issue::UnattachedModifier {
                frame_index: 1,
                opcode: "FINF".to_string()
            },
            Issue::UnattachedModifier {
                frame_index: 4,
                opcode: "NLPR".to_string()
            },
            Issue::UnattachedModifier {
                frame_index: 5,
                opcode: "ACLD".to_string()
            },
        ]
    );
}

// ── Deterministic fuzz ───────────────────────────────────────────────────

/// xorshift64: a fixed seed gives the same cases on every run.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next_u64() % bound
    }

    fn between(&mut self, low: u64, high: u64) -> u64 {
        low + self.below(high - low + 1)
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    fn index(&mut self, len: usize) -> usize {
        usize::try_from(self.below(u64::try_from(len).unwrap())).unwrap()
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.index(items.len())]
    }

    fn text(&mut self, alphabet: &[char], max_len: usize) -> String {
        let len = self.index(max_len + 1);
        let mut out = String::new();
        for _ in 0..len {
            out.push(self.pick(alphabet));
        }
        out
    }

    fn digits(&mut self, len: usize) -> String {
        let mut out = String::new();
        for _ in 0..len {
            out.push(self.pick(&DIGITS));
        }
        out
    }

    fn small(&mut self, low: u64, high: u64) -> u8 {
        u8::try_from(self.between(low, high)).unwrap()
    }
}

const DIGITS: [char; 10] = ['0', '1', '2', '3', '4', '5', '6', '7', '8', '9'];
/// Name characters: Cyrillic incl. Ukrainian letters, Latin, digits,
/// punctuation and spaces, but no `#` (prefixes are made on purpose).
const NAME_CHARS: [char; 28] = [
    'А', 'Б', 'в', 'г', 'ґ', 'Ґ', 'є', 'і', 'ї', 'Я', 'ю', 'ш', 'a', 'b', 'Z', 'q', '0', '1', '5',
    '9', ' ', ' ', '-', '.', '%', '"', '/', '№',
];
const ALNUM: [char; 16] = [
    'A', 'B', 'X', 'Z', '0', '1', '2', '7', '9', 'П', 'М', 'Ї', 'к', 'z', '*', '-',
];
const ADJUSTMENTS: [(&str, AdjustmentKind, bool); 11] = [
    ("mDIS", AdjustmentKind::Discount, true),
    ("SERT", AdjustmentKind::GiftCertificate, false),
    ("mSRT", AdjustmentKind::GiftCertificate, true),
    ("BONS", AdjustmentKind::Bonus, false),
    ("mBNS", AdjustmentKind::Bonus, true),
    ("CLCR", AdjustmentKind::ClubCard, false),
    ("mCLC", AdjustmentKind::ClubCard, true),
    ("AVNS", AdjustmentKind::Advance, false),
    ("mAVN", AdjustmentKind::Advance, true),
    ("BAAR", AdjustmentKind::GoodsReceived, true),
    ("BAAV", AdjustmentKind::AdvanceRefund, false),
];
const TAX_KINDS: [TaxKind; 3] = [
    TaxKind::Included,
    TaxKind::OverlaidAdded,
    TaxKind::OverlaidSubtracted,
];

fn gen_taxes(rng: &mut Rng, format: LineFormat) -> (Vec<TaxLetter>, Vec<TaxParam>) {
    let count = rng.index(3);
    let mut letters: Vec<TaxGroup> = Vec::new();
    for _ in 0..count {
        letters.push(rng.pick(&TaxGroup::ALL));
    }
    match format {
        LineFormat::Mode2 => (groups(&letters), Vec::new()),
        LineFormat::Mode0 => {
            letters.sort_unstable();
            letters.dedup();
            let mut params = Vec::new();
            for slot in letters {
                params.push(TaxParam {
                    slot,
                    letter: TaxLetter::Group(slot),
                    kind: rng.pick(&TAX_KINDS),
                    rate: u16::try_from(rng.below(10_000)).unwrap(),
                });
            }
            (params.iter().map(|p| p.letter).collect(), params)
        }
    }
}

#[allow(clippy::too_many_lines)]
fn gen_line(rng: &mut Rng) -> Line {
    let format = if rng.chance(25) {
        LineFormat::Mode0
    } else {
        LineFormat::Mode2
    };
    let (head, tail, max_raw, max_article) = match format {
        LineFormat::Mode2 => (24, 104, 999_999, 999_999_999),
        LineFormat::Mode0 => (12, 31, 99_999, 35_999),
    };
    let uktzed = rng.chance(30).then(|| rng.digits(10));
    let prefix_len = if uktzed.is_some() { 11 } else { 0 };
    let goods = rng
        .text(&NAME_CHARS, head + tail - prefix_len)
        .trim_end()
        .to_string();
    let name = match &uktzed {
        Some(code) => format!("{code}#{goods}"),
        None => goods.clone(),
    };
    let divisible = rng.chance(30);
    let raw_quantity = if rng.chance(10) {
        0
    } else if divisible {
        rng.between(10, max_raw)
    } else {
        rng.between(1, 999)
    };
    let raw_quantity = u32::try_from(raw_quantity).unwrap();
    let price = rng.between(100, 1_000_000);
    let sum = expected_sum(raw_quantity, divisible, price);
    let (taxes, tax_params) = gen_taxes(rng, format);
    let calc_order = (taxes.len() == 2 && rng.chance(50)).then(|| CalcOrder {
        frame_index: 0,
        first: taxes[1],
        second: taxes[0],
    });
    let adjustment = rng.chance(30).then(|| {
        let kind = if rng.chance(50) {
            DiscountDirection::Discount
        } else {
            DiscountDirection::Markup
        };
        let amount = match kind {
            DiscountDirection::Discount => rng.between(0, sum),
            DiscountDirection::Markup => rng.between(0, 100_000),
        };
        LineAdjustment {
            kind,
            name: rng.text(&NAME_CHARS, 13).trim_end().to_string(),
            amount,
        }
    });
    let mut excise_stamps = Vec::new();
    if rng.chance(25) {
        for _ in 0..rng.between(1, 6) {
            let text = rng.text(&ALNUM, 40);
            excise_stamps.push(ExciseStamp {
                frame_index: 0,
                declared_len: chars(&text),
                text,
            });
        }
    }
    Line {
        frame_index: 0,
        format,
        direction: if rng.chance(25) {
            ReceiptDirection::Return
        } else {
            ReceiptDirection::Sale
        },
        name,
        uktzed,
        goods_name: goods,
        sum,
        price,
        quantity: Quantity {
            raw: raw_quantity,
            divisible,
        },
        reserved: '0',
        taxes,
        tax_params,
        calc_order,
        article: u32::try_from(rng.between(0, max_article)).unwrap(),
        adjustment,
        barcode: rng.chance(30).then(|| {
            let len = 8 + rng.index(6);
            rng.digits(len)
        }),
        long_name: rng.chance(20).then(|| rng.text(&NAME_CHARS, 86)),
        excise_stamps,
        goods_group: None,
    }
}

fn gen_slip(rng: &mut Rng, number: u8) -> CardSlip {
    CardSlip {
        frame_index: 0,
        number,
        payment_form: rng.small(0, 99),
        merchant_id: rng.text(&ALNUM, 20),
        terminal_id: rng.text(&ALNUM, 20),
        operation_type: rng.text(&ALNUM, 20),
        pan: rng.text(&ALNUM, 20),
        approval_code: rng.text(&ALNUM, 20),
        payment_system: rng.text(&ALNUM, 20),
        transaction_code: rng.text(&ALNUM, 20),
        fee: rng.below(1_000_000),
        cashier_signature: rng.small(0, 1),
        cardholder_signature: rng.small(0, 1),
        rest: String::new(),
    }
}

/// Spread `due` over `forms` (ascending) in positive parts; cash may get
/// change on top.
fn split_due(rng: &mut Rng, due: u64, forms: &[u8]) -> Vec<Payment> {
    if due == 0 {
        return Vec::new();
    }
    let take = forms.len().min(usize::try_from(due).unwrap());
    let mut left = due;
    let mut paid = Vec::new();
    for (i, &form) in forms[..take].iter().enumerate() {
        let still_to_come = u64::try_from(take - i - 1).unwrap();
        let amount = if still_to_come == 0 {
            left
        } else {
            rng.between(1, left - still_to_come)
        };
        left -= amount;
        paid.push(Payment {
            form,
            amount,
            extended_id: None,
        });
    }
    if paid[0].form == 0 && rng.chance(30) {
        paid[0].amount += rng.between(1, 10_000);
    }
    paid
}

fn gen_close(rng: &mut Rng, sale: u64, returns: u64, events: &mut Vec<Ev>) -> Close {
    let extended = rng.chance(30);
    let max_form = if extended { 19 } else { 3 };
    let mut forms: Vec<u8> = Vec::new();
    for _ in 0..rng.between(1, 3) {
        forms.push(rng.small(0, max_form));
    }
    if extended && forms.iter().all(|&f| f < 4) {
        forms.push(rng.small(4, 19));
    }
    forms.sort_unstable();
    forms.dedup();
    let mut paid = split_due(rng, sale.abs_diff(returns), &forms);
    if !paid.is_empty() && rng.chance(30) {
        let top = paid.last().map_or(0, |p| usize::from(p.form));
        let mut ids = vec![0u8; (top + 1).max(4)];
        for payment in &mut paid {
            if rng.chance(70) {
                let id = rng.small(1, 50);
                ids[usize::from(payment.form)] = id;
                payment.extended_id = Some(id);
            }
        }
        events.push(Ev::Fopl(ids));
    }
    let rrn = if rng.chance(40) {
        let text = rng.text(&ALNUM, if extended { 30 } else { 20 });
        // `COMP` cannot carry an empty RRN; `comp` can (`TR00`).
        (extended || !text.is_empty()).then_some(text)
    } else {
        None
    };
    Close {
        frame_index: 0,
        command: if extended {
            CloseCommand::Extended
        } else {
            CloseCommand::Comp
        },
        sale_total: sale,
        return_total: returns,
        payments: paid,
        rrn,
    }
}

/// A consistent receipt: sums, totals and payments add up, so `check`
/// must find nothing.
fn gen_receipt(rng: &mut Rng) -> Vec<Ev> {
    let mut events = Vec::new();
    if rng.chance(20) {
        events.push(Ev::Bchn(rng.digits(10)));
    }
    if rng.chance(80) {
        events.push(Ev::Prep(rng.text(&NAME_CHARS, 15)));
    }
    let mut sides = [0i128, 0i128];
    let mut group_open = false;
    for _ in 0..rng.between(1, 5) {
        if !group_open && rng.chance(15) {
            events.push(Ev::GroupOpen(rng.text(&NAME_CHARS, 21)));
            group_open = true;
        }
        let line = gen_line(rng);
        let direction = line.direction;
        let side = usize::from(direction == ReceiptDirection::Return);
        sides[side] += line_net(&line);
        events.push(Ev::Line(line));
        if group_open && rng.chance(40) {
            let discount = rng.text(&NAME_CHARS, 22).trim_end().to_string();
            events.push(Ev::GroupClose(discount, rng.text(&NAME_CHARS, 20)));
            group_open = false;
        }
        if rng.chance(15) {
            let (opcode, kind, negative) = rng.pick(&ADJUSTMENTS);
            let amount = rng.between(0, 5000);
            if !negative || sides[side] >= i128::from(amount) {
                sides[side] += if negative {
                    -i128::from(amount)
                } else {
                    i128::from(amount)
                };
                let mut taxes = Vec::new();
                for _ in 0..rng.index(3) {
                    taxes.push(rng.pick(&TaxGroup::ALL));
                }
                let mut made = adjustment(opcode, kind, negative, direction, amount, &taxes);
                made.description = rng.text(&NAME_CHARS, 40);
                events.push(Ev::Adjustment(made));
            }
        }
    }
    if rng.chance(20) {
        for number in 1..=rng.small(1, 3) {
            events.push(Ev::Slip(gen_slip(rng, number)));
        }
    }
    if rng.chance(10) {
        events.push(Ev::Other(
            "TEXT".to_string(),
            format!("100{}", rng.text(&NAME_CHARS, 30)),
        ));
    }
    let cancelled = rng.chance(10);
    if cancelled && rng.chance(50) {
        events.push(Ev::Cancel);
        return events;
    }
    let sale = u64::try_from(sides[0]).unwrap();
    let returns = u64::try_from(sides[1]).unwrap();
    let close = gen_close(rng, sale, returns, &mut events);
    events.push(Ev::Close(close));
    if cancelled {
        events.push(Ev::Cancel);
    }
    events
}

#[test]
fn fuzz_generated_receipts_round_trip_and_check_clean() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    for case in 0..600 {
        let (frames, want) = encode(gen_receipt(&mut rng));
        let got =
            parse_receipt(&frames).unwrap_or_else(|e| panic!("case {case}: {e}\n{frames:#?}"));
        assert_eq!(got, want, "case {case}");
        let issues = got.check();
        assert!(issues.is_empty(), "case {case}: {issues:?}\n{frames:#?}");
    }
}

const FUZZ_OPCODES: [&str; 22] = [
    "BCHN", "PREP", "FICD", "BFCD", "FISC", "BFIS", "NLPR", "ACLD", "FINF", "TGCD", "GRBG", "GREN",
    "PSDt", "CSHG", "FOPL", "mDIS", "SERT", "BAAR", "COMP", "comp", "CANC", "CTXT",
];

fn parse_and_check(frames: &[RawFrame]) {
    if let Ok(receipt) = parse_receipt(frames) {
        let _ = receipt.check();
        let _ = receipt.computed_totals();
    }
}

#[test]
fn fuzz_arbitrary_bytes_never_panic() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for _ in 0..4000 {
        let mut frames = Vec::new();
        for _ in 0..rng.between(0, 6) {
            let len = rng.index(200);
            let mut bytes = Vec::new();
            for _ in 0..len {
                bytes.push(u8::try_from(rng.below(256)).unwrap());
            }
            let text = cp866::decode(&bytes);
            if rng.chance(70) {
                frames.push(raw(rng.pick(&FUZZ_OPCODES), text));
            } else {
                let opcode: String = text.chars().take(4).collect();
                frames.push(raw(&opcode, text.chars().skip(4).collect::<String>()));
            }
        }
        parse_and_check(&frames);
    }
}

const MUTATION_CHARS: [char; 12] = [
    '0', '9', ' ', '-', '+', '#', 'T', 'R', 'А', 'З', 'Ї', '\u{0}',
];

fn mutate(rng: &mut Rng, frames: &mut Vec<RawFrame>) {
    if frames.is_empty() {
        return;
    }
    let i = rng.index(frames.len());
    match rng.below(6) {
        0 => {
            let keep = rng.index(chars(&frames[i].body) + 1);
            frames[i].body = cut(&frames[i].body, keep);
        }
        1 => {
            let len = chars(&frames[i].body);
            if len > 0 {
                let at = rng.index(len);
                frames[i].body = put(&frames[i].body, at, rng.pick(&MUTATION_CHARS));
            }
        }
        2 => {
            frames.remove(i);
        }
        3 => {
            let copy = frames[i].clone();
            frames.insert(i, copy);
        }
        4 => {
            let j = rng.index(frames.len());
            frames.swap(i, j);
        }
        _ => frames[i].body.push(rng.pick(&MUTATION_CHARS)),
    }
}

#[test]
fn fuzz_mutated_receipts_never_panic() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    for _ in 0..2000 {
        let (mut frames, _) = encode(gen_receipt(&mut rng));
        for _ in 0..rng.between(1, 3) {
            mutate(&mut rng, &mut frames);
        }
        parse_and_check(&frames);
    }
}
