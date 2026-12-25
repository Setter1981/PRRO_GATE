//! Invented fixtures: an invented shop, invented items, invented numbers. No personal data.
#![allow(dead_code)]

use prro_print::{
    AdvanceTotals, CashAdvance, DocNumber, Document, Line, LocalDate, LocalDateTime, PayClass,
    Payment, PeriodReport, Receipt, RegisterProfile, ReportPayment, ReportSection, ShiftReport,
    Slip, Stamp, TaxKind, TaxLine, TaxRate, ZRef,
};

/// 64 lower-case hex characters, obviously invented.
pub const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
pub const FN: &str = "1234567890";

pub fn profile() -> RegisterProfile {
    let mut p = RegisterProfile::new(FN, "12345678");
    p.org_name = "ТОВ «ВИГАДАНА КРАМНИЦЯ»".into();
    p.point_name = "Магазин «Приклад»".into();
    p.address = "м. Умовне, вул. Вигадана, буд. 1".into();
    p.vat_number = Some("123456789012".into());
    // Invented: the real product name is not decided yet.
    p.product_line = "ПРРО «Назва продукту»".into();
    p.footer_lines = vec!["Дякуємо за покупку!".into()];
    p
}

pub fn test_profile() -> RegisterProfile {
    let mut p = profile();
    p.test_mode = true;
    p
}

pub fn at() -> LocalDateTime {
    LocalDateTime {
        year: 2026,
        month: 12,
        day: 5,
        hour: 10,
        minute: 51,
        second: 40,
    }
}

pub fn online(number: &str) -> Stamp {
    Stamp {
        number: DocNumber::Online(number.into()),
        issued_at: at(),
        doc_hash_hex: Some(HASH.into()),
        cashier: Some("Тестовий Касир".into()),
    }
}

pub fn offline(number: &str) -> Stamp {
    Stamp {
        number: DocNumber::Offline(number.into()),
        issued_at: LocalDateTime {
            hour: 9,
            minute: 5,
            second: 7,
            ..at()
        },
        doc_hash_hex: Some(HASH.into()),
        cashier: Some("Тестовий Касир".into()),
    }
}

pub fn line(name: &str, qty_milli: i64, price_kop: i64, sum_kop: i64, letters: &str) -> Line {
    Line {
        name: name.into(),
        code: None,
        uktzed: None,
        barcode: None,
        excise_stamps: Vec::new(),
        qty_milli,
        unit: None,
        price_kop,
        sum_kop,
        adjust_kop: 0,
        tax_letters: letters.into(),
    }
}

pub fn vat(letter: &str, rate: &str, turnover_kop: i64, tax_kop: i64) -> TaxLine {
    TaxLine {
        kind: TaxKind::Vat,
        letter: letter.into(),
        rate: TaxRate::Percent(rate.into()),
        turnover_kop,
        tax_kop,
    }
}

pub fn excise(turnover_kop: i64, tax_kop: i64) -> TaxLine {
    TaxLine {
        kind: TaxKind::Levy {
            name: "АКЦ.ПОД.".into(),
        },
        letter: "Г".into(),
        rate: TaxRate::Percent("5.00".into()),
        turnover_kop,
        tax_kop,
    }
}

pub fn cash(sum_kop: i64) -> Payment {
    Payment {
        class: PayClass::Cash,
        form_name: "ГОТІВКА".into(),
        sum_kop,
        slip: None,
    }
}

pub fn card(sum_kop: i64, slip: Option<Slip>) -> Payment {
    Payment {
        class: PayClass::Cashless,
        form_name: "КАРТКА".into(),
        sum_kop,
        slip,
    }
}

pub fn slip(operation: &str) -> Slip {
    Slip {
        merchant: Some("ЕКВАЙР 000000001".into()),
        terminal: Some("T0000001".into()),
        fee_kop: None,
        operation: Some(operation.into()),
        card: Some("4111XXXXXXXX1111".into()),
        payment_system: Some("ПС-ПРИКЛАД".into()),
        auth_code: Some("123456".into()),
        rrn: Some("000000000001".into()),
    }
}

/// The minimum a 1C configuration sends: names, quantities, prices, sums, tax letter, one
/// payment.
pub fn sale_receipt() -> Receipt {
    Receipt {
        comments_above: Vec::new(),
        lines: vec![
            line("Хліб «Київський» житній, м’який", 1000, 2850, 2850, "А"),
            line("Молоко пастеризоване 2,5% 900 г", 2000, 4290, 8580, "А"),
        ],
        comments_below: Vec::new(),
        payments: vec![cash(11430)],
        total_kop: 11430,
        taxes: vec![vat("А", "20.00", 11430, 1905)],
        rounding_kop: None,
        change_kop: None,
    }
}

pub fn sale() -> Document {
    Document::Sale {
        stamp: online("987654321"),
        receipt: sale_receipt(),
    }
}

/// Every conditional block of a receipt switched on.
pub fn sale_full() -> Document {
    let mut wine = line("Вино столове біле сухе 0,75 л", 1000, 21000, 21000, "АГ");
    wine.code = Some("2001".into());
    wine.uktzed = Some("2204219300".into());
    wine.excise_stamps = vec!["АБВГ123456".into()];
    let mut sweets = line(
        "Набір цукерок шоколадних асорті «Святковий вечір» з горіхами",
        1000,
        25000,
        25000,
        "А",
    );
    sweets.code = Some("3001".into());
    sweets.adjust_kop = -2500;
    let mut apples = line("Яблука", 1250, 4002, 5003, "А");
    apples.unit = Some("кг".into());
    apples.adjust_kop = 100;
    Document::Sale {
        stamp: online("987654322"),
        receipt: Receipt {
            comments_above: vec!["Замовлення № 15".into()],
            lines: vec![wine, sweets, apples],
            comments_below: vec!["Гарантія 14 днів".into()],
            payments: vec![cash(20000), card(28600, Some(slip("ОПЛАТА")))],
            total_kop: 48603,
            taxes: vec![vat("А", "20.00", 48603, 7934), excise(21000, 1000)],
            rounding_kop: Some(-3),
            change_kop: Some(1000),
        },
    }
}

/// The invented 13-digit barcode of the wine.
pub const WINE_BARCODE: &str = "4820000000017";
/// The invented 13-digit barcode of the bread.
pub const BREAD_BARCODE: &str = "4820000000024";

/// A 64-character barcode (the longest a `BARCODE` column holds in the tax service's check
/// schema, `Str64`; the gateway's ingress puts no limit on it): `0123456789` repeated.
pub fn long_barcode() -> String {
    "0123456789".repeat(7)[..64].to_string()
}

/// Row 8: items with a barcode. The wine has UKTZED, barcode, article code and an excise stamp;
/// the bread a barcode and an article code (no UKTZED); the milk only a 64-character barcode
/// that wraps.
pub fn sale_barcode() -> Document {
    let mut wine = line("Вино столове біле сухе 0,75 л", 1000, 21000, 21000, "АГ");
    wine.code = Some("2001".into());
    wine.uktzed = Some("2204219300".into());
    wine.barcode = Some(WINE_BARCODE.into());
    wine.excise_stamps = vec!["АБВГ123456".into()];
    let mut bread = line("Хліб «Київський» житній, м’який", 1000, 2850, 2850, "А");
    bread.barcode = Some(BREAD_BARCODE.into());
    bread.code = Some("1001".into());
    let mut milk = line("Молоко пастеризоване 2,5% 900 г", 2000, 4290, 8580, "А");
    milk.barcode = Some(long_barcode());
    Document::Sale {
        stamp: online("987654323"),
        receipt: Receipt {
            comments_above: Vec::new(),
            lines: vec![wine, bread, milk],
            comments_below: Vec::new(),
            payments: vec![cash(32430)],
            total_kop: 32430,
            taxes: vec![vat("А", "20.00", 32430, 5405), excise(21000, 1000)],
            rounding_kop: None,
            change_kop: None,
        },
    }
}

pub fn sale_offline() -> Document {
    Document::Sale {
        stamp: offline("4321.1.1234"),
        receipt: sale_receipt(),
    }
}

pub fn return_doc() -> Document {
    Document::Return {
        stamp: online("987654330"),
        receipt: Receipt {
            comments_above: Vec::new(),
            lines: vec![line(
                "Молоко пастеризоване 2,5% 900 г",
                1000,
                4290,
                4290,
                "А",
            )],
            comments_below: Vec::new(),
            payments: vec![card(4290, Some(slip("ПОВЕРНЕННЯ")))],
            total_kop: 4290,
            taxes: vec![vat("А", "20.00", 4290, 715)],
            rounding_kop: None,
            change_kop: None,
        },
    }
}

/// 50.51 of goods given back in cash: 50.50 handed out.
pub fn return_rounded() -> Document {
    Document::Return {
        stamp: online("987654331"),
        receipt: Receipt {
            comments_above: Vec::new(),
            lines: vec![line("Цукерки", 1000, 5051, 5051, "А")],
            comments_below: Vec::new(),
            payments: vec![cash(5050)],
            total_kop: 5051,
            taxes: vec![vat("А", "20.00", 5051, 842)],
            rounding_kop: Some(-1),
            change_kop: None,
        },
    }
}

pub fn service_in() -> Document {
    Document::ServiceIn {
        stamp: online("987654301"),
        amount_kop: 100000,
    }
}

pub fn service_out() -> Document {
    Document::ServiceOut {
        stamp: online("987654340"),
        amount_kop: 25050,
    }
}

pub fn cash_advance() -> Document {
    let mut s = slip("ВИДАЧА ГОТІВКИ");
    s.fee_kop = Some(500);
    Document::CashAdvance {
        stamp: online("987654335"),
        advance: CashAdvance {
            comments_above: Vec::new(),
            sum_kop: 50000,
            slip: Some(s),
            comments_below: Vec::new(),
        },
    }
}

fn sales_section(count: Option<u64>) -> ReportSection {
    ReportSection {
        receipt_count: count,
        payments: vec![
            ReportPayment {
                class: PayClass::Cash,
                form_name: "ГОТІВКА".into(),
                sum_kop: 1234567,
            },
            ReportPayment {
                class: PayClass::Cashless,
                form_name: "КАРТКА".into(),
                sum_kop: 2345678,
            },
        ],
        taxes: vec![
            vat("А", "20.00", 3290000, 548333),
            vat("Б", "7.00", 80245, 5250),
            excise(210000, 10000),
        ],
        total_kop: 3580245,
        not_subject_to_vat_kop: 210009,
        tax_total_kop: 563583,
        rounding_down_kop: Some(12),
        rounding_up_kop: Some(3),
    }
}

fn returns_section(count: Option<u64>) -> ReportSection {
    ReportSection {
        receipt_count: count,
        payments: vec![ReportPayment {
            class: PayClass::Cashless,
            form_name: "КАРТКА".into(),
            sum_kop: 8580,
        }],
        taxes: vec![vat("А", "20.00", 8580, 1430)],
        total_kop: 8580,
        not_subject_to_vat_kop: 0,
        tax_total_kop: 1430,
        rounding_down_kop: None,
        rounding_up_kop: None,
    }
}

pub fn shift_report() -> ShiftReport {
    ShiftReport {
        sales: sales_section(Some(42)),
        returns: Some(returns_section(Some(2))),
        service_in_kop: 100000,
        service_out_kop: 25050,
        cash_in_safe_kop: Some(1309517),
        advances: Some(AdvanceTotals {
            count: 3,
            sum_kop: 150000,
        }),
    }
}

pub fn z_report() -> Document {
    Document::ZReport {
        stamp: online("987654399"),
        z_number: 15,
        report: shift_report(),
    }
}

pub fn x_report() -> Document {
    Document::XReport {
        at: at(),
        x_number: Some(3),
        shift_number: Some(15),
        report: shift_report(),
    }
}

pub fn period_report() -> Document {
    let date = |day| LocalDate {
        year: 2026,
        month: 12,
        day,
    };
    Document::PeriodReport {
        at: at(),
        report: PeriodReport {
            period_label: "01.12.2026 - 11.12.2026".into(),
            first: ZRef {
                z_number: 5,
                date: date(1),
            },
            last: ZRef {
                z_number: 15,
                date: date(11),
            },
            z_count: 11,
            sales: sales_section(None),
            returns: Some(returns_section(None)),
            advances: Some(AdvanceTotals {
                count: 3,
                sum_kop: 150000,
            }),
        },
    }
}

pub fn shift_open() -> Document {
    Document::ShiftOpen {
        stamp: online("987654300"),
    }
}

pub fn offline_begin() -> Document {
    Document::OfflineBegin {
        stamp: offline("4321.1.1"),
    }
}

pub fn offline_end() -> Document {
    Document::OfflineEnd {
        stamp: offline("4321.1.1235"),
    }
}

/// Every golden case: (file stem, profile, document).
pub fn cases() -> Vec<(&'static str, RegisterProfile, Document)> {
    vec![
        ("sale", profile(), sale()),
        ("sale_full", profile(), sale_full()),
        ("sale_barcode", profile(), sale_barcode()),
        ("sale_offline", profile(), sale_offline()),
        ("sale_test", test_profile(), sale()),
        ("return", profile(), return_doc()),
        ("return_rounded", profile(), return_rounded()),
        ("service_in", profile(), service_in()),
        ("service_out", profile(), service_out()),
        ("cash_advance", profile(), cash_advance()),
        ("z_report", profile(), z_report()),
        ("x_report", profile(), x_report()),
        ("period_report", profile(), period_report()),
        ("shift_open", profile(), shift_open()),
        ("offline_begin", profile(), offline_begin()),
        ("offline_end", profile(), offline_end()),
    ]
}
