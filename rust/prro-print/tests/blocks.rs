//! Focused tests: each conditional block on and off, titles per kind, the online/offline
//! stamp, the QR placement, refusals, and the decided defaults.

mod support;

use prro_print::{
    layout, link_for, render_text, DocNumber, Document, LayoutError, LayoutOptions, LocalDateTime,
    PayClass, PrintItem, RegisterProfile, Slip, TaxKind, TaxLine, TaxRate, Width,
};
use support::*;

fn items_with(doc: &Document, p: &RegisterProfile, opts: &LayoutOptions) -> Vec<PrintItem> {
    layout(doc, p, opts).expect("layout")
}

fn items(doc: &Document, p: &RegisterProfile) -> Vec<PrintItem> {
    items_with(doc, p, &LayoutOptions::default())
}

/// `left` of every text item (and `left … right` for a split), in order.
fn texts(items: &[PrintItem]) -> Vec<String> {
    items
        .iter()
        .filter_map(|i| match i {
            PrintItem::Text { left, right, .. } => Some(match right {
                Some(r) => format!("{left} … {r}"),
                None => left.clone(),
            }),
            _ => None,
        })
        .collect()
}

fn has(items: &[PrintItem], text: &str) -> bool {
    texts(items).iter().any(|t| t == text)
}

fn pos(items: &[PrintItem], text: &str) -> usize {
    texts(items)
        .iter()
        .position(|t| t == text)
        .unwrap_or_else(|| panic!("`{text}` not found in {:#?}", texts(items)))
}

fn receipt_mut(doc: &mut Document) -> &mut prro_print::Receipt {
    match doc {
        Document::Sale { receipt, .. } | Document::Return { receipt, .. } => receipt,
        _ => panic!("not a receipt"),
    }
}

fn stamp_mut(doc: &mut Document) -> &mut prro_print::Stamp {
    match doc {
        Document::Sale { stamp, .. }
        | Document::Return { stamp, .. }
        | Document::ServiceIn { stamp, .. }
        | Document::ServiceOut { stamp, .. }
        | Document::CashAdvance { stamp, .. }
        | Document::ZReport { stamp, .. }
        | Document::ShiftOpen { stamp }
        | Document::OfflineBegin { stamp }
        | Document::OfflineEnd { stamp } => stamp,
        _ => panic!("no stamp"),
    }
}

fn separators(items: &[PrintItem]) -> usize {
    items
        .iter()
        .filter(|i| matches!(i, PrintItem::Separator))
        .count()
}

#[test]
fn defaults_are_the_operators_decisions() {
    let p = RegisterProfile::new(FN, "1");
    assert!(p.show_slip, "D6: card slip on by default");
    assert!(!p.show_cashier, "D5: no cashier name");
    assert!(p.product_line.is_empty(), "D3: no product name default");
    assert!(
        p.footer_lines.is_empty(),
        "footer: client's own text, empty"
    );
    assert!(!p.test_mode);
    let o = LayoutOptions::default();
    assert!(!o.copy, "D4: no КОПІЯ");
    assert_eq!((o.feed_lines, o.cut), (3, true));
}

#[test]
fn quantity_line_is_printed_also_for_quantity_one_and_unit_follows_it() {
    let it = items(&sale_full(), &profile());
    assert!(has(&it, "1.000 x … 210.00"));
    assert!(has(&it, "1.250 кг x … 40.02"));
}

#[test]
fn uktzed_code_and_excise_lines_sit_between_quantity_and_name_only_when_present() {
    let it = items(&sale_full(), &profile());
    let qty = pos(&it, "1.000 x … 210.00");
    assert_eq!(pos(&it, "2204219300"), qty + 1);
    assert_eq!(pos(&it, "2001"), qty + 2);
    assert_eq!(pos(&it, "А.М. АБВГ123456"), qty + 3);
    assert_eq!(
        pos(&it, "Вино столове біле сухе 0,75 л … 210.00 АГ"),
        qty + 4
    );

    let mut doc = sale_full();
    receipt_mut(&mut doc).lines[0].excise_stamps = vec!["АБВГ000001".into(), "АБВГ000002".into()];
    let two = items(&doc, &profile());
    assert_eq!(
        pos(&two, "А.М. АБВГ000002"),
        pos(&two, "А.М. АБВГ000001") + 1
    );
    // A long stamp value wraps like any other long line, label first.
    receipt_mut(&mut doc).lines[0].excise_stamps = vec!["X".repeat(40)];
    let long = render_text(&items(&doc, &profile()), Width::PAPER_58);
    let first = long
        .iter()
        .position(|l| l.trim_end() == "А.М.")
        .expect("label on its own line before the hard-broken value");
    assert_eq!(long[first + 1], "X".repeat(29));
    assert_eq!(long[first + 2].trim_end(), "X".repeat(11));

    let plain = items(&sale(), &profile());
    let qty = pos(&plain, "1.000 x … 28.50");
    assert_eq!(
        pos(&plain, "Хліб «Київський» житній, м’який … 28.50 А"),
        qty + 1
    );
}

#[test]
fn discount_and_surcharge_rows_appear_only_for_an_adjusted_line() {
    let it = items(&sale_full(), &profile());
    assert!(has(&it, "ЗНИЖКА … -25.00 А"));
    assert!(has(&it, "НАЦІНКА … 1.00 А"));
    let plain = items(&sale(), &profile());
    assert!(!texts(&plain).iter().any(|t| t.starts_with("ЗНИЖКА")));
    assert!(!texts(&plain).iter().any(|t| t.starts_with("НАЦІНКА")));
}

#[test]
fn card_slip_block_follows_the_profile_switch_and_the_data() {
    let on = items(&sale_full(), &profile());
    for line in [
        "ЕКВАЙР 000000001",
        "ТЕРМІНАЛ: T0000001",
        "ОПЛАТА",
        "ЕПЗ: 4111XXXXXXXX1111",
        "ПЛАТІЖНА СИСТЕМА:ПС-ПРИКЛАД",
        "КОД АВТОРИЗАЦІЇ:123456",
        "КОД ТРАНЗ.:000000000001",
    ] {
        assert!(has(&on, line), "{line}");
    }
    let mut p = profile();
    p.show_slip = false;
    let off = items(&sale_full(), &p);
    assert!(!has(&off, "ТЕРМІНАЛ: T0000001"));
    assert_eq!(
        separators(&on),
        separators(&off) + 1,
        "the slip's own separator"
    );

    // A slip with no values prints nothing, not even its separator.
    let mut doc = sale_full();
    receipt_mut(&mut doc).payments[1].slip = Some(Slip::default());
    assert_eq!(separators(&items(&doc, &profile())), separators(&off));

    // The fee line, when present.
    assert!(has(
        &items(&cash_advance(), &profile()),
        "КОМІСІЯ: 5.00 грн"
    ));
    assert!(!texts(&on).iter().any(|t| t.starts_with("КОМІСІЯ")));
}

#[test]
fn rounding_to_pay_and_change() {
    let it = items(&sale_full(), &profile());
    assert!(has(&it, "СУМА … 486.03 грн"));
    assert!(has(&it, "ЗАОКРУГЛЕННЯ … -0.03"));
    assert!(has(&it, "ДО СПЛАТИ … 486.00 грн"));
    assert!(has(&it, "РЕШТА … 10.00 грн"));
    assert!(pos(&it, "ЗАОКРУГЛЕННЯ … -0.03") < pos(&it, "ДО СПЛАТИ … 486.00 грн"));
    assert!(pos(&it, "ДО СПЛАТИ … 486.00 грн") < pos(&it, "РЕШТА … 10.00 грн"));

    let plain = items(&sale(), &profile());
    assert!(has(&plain, "ДО СПЛАТИ … 114.30 грн"), "always on a sale");
    assert!(!texts(&plain).iter().any(|t| t.starts_with("ЗАОКРУГЛЕННЯ")));
    assert!(!texts(&plain).iter().any(|t| t.starts_with("РЕШТА")));

    let mut up = sale();
    receipt_mut(&mut up).rounding_kop = Some(2);
    assert!(has(&items(&up, &profile()), "ДО СПЛАТИ … 114.32 грн"));
}

/// ФКЧ-2 row 19: «СУМА» of a rounded return is what was handed out; the goods' total and the
/// rounding stand above it. Rounded up or down; without a rounding there is only the total.
#[test]
fn a_rounded_return_totals_what_was_handed_out() {
    let totals = |doc: &Document| -> Vec<String> {
        let all = texts(&items(doc, &profile()));
        let from = all.iter().position(|t| t.starts_with("ГОТІВКА")).unwrap();
        let to = all.iter().position(|t| t.starts_with("ПДВ")).unwrap();
        all[from..to].to_vec()
    };
    let mut doc = return_rounded();
    assert_eq!(
        totals(&doc),
        [
            "ГОТІВКА … 50.50 грн",
            "ПРОМІЖНА СУМА … 50.51 грн",
            "ЗАОКРУГЛЕННЯ … -0.01",
            "СУМА … 50.50 грн",
        ]
    );
    receipt_mut(&mut doc).rounding_kop = Some(4);
    receipt_mut(&mut doc).payments = vec![cash(5055)];
    assert_eq!(
        totals(&doc),
        [
            "ГОТІВКА … 50.55 грн",
            "ПРОМІЖНА СУМА … 50.51 грн",
            "ЗАОКРУГЛЕННЯ … 0.04",
            "СУМА … 50.55 грн",
        ]
    );
    receipt_mut(&mut doc).rounding_kop = None;
    receipt_mut(&mut doc).payments = vec![cash(5051)];
    assert_eq!(totals(&doc), ["ГОТІВКА … 50.51 грн", "СУМА … 50.51 грн"]);
}

#[test]
fn sale_lists_each_cashless_payment_with_its_form_and_a_return_only_the_class_total() {
    let mut doc = sale();
    receipt_mut(&mut doc).payments = vec![card(5000, None), card(6430, None)];
    let it = items(&doc, &profile());
    assert_eq!(
        pos(&it, " КАРТКА"),
        pos(&it, "БЕЗГОТІВКОВА … 50.00 грн") + 1
    );
    assert!(has(&it, "БЕЗГОТІВКОВА … 64.30 грн"));
    assert!(!texts(&it).iter().any(|t| t.starts_with("ГОТІВКА")));

    let mut ret = return_doc();
    receipt_mut(&mut ret).payments = vec![card(2000, None), card(2290, None)];
    let it = items(&ret, &profile());
    assert!(has(&it, "БЕЗГОТІВКОВА … 42.90 грн"));
    assert!(!has(&it, " КАРТКА"));

    let mut mixed = sale();
    receipt_mut(&mut mixed).payments = vec![
        cash(1000),
        cash(430),
        prro_print::Payment {
            class: PayClass::Other,
            form_name: "СЕРТИФІКАТ".into(),
            sum_kop: 10000,
            slip: None,
        },
    ];
    let it = items(&mixed, &profile());
    assert!(has(&it, "ГОТІВКА … 14.30 грн"), "cash: one class total");
    assert_eq!(pos(&it, " СЕРТИФІКАТ"), pos(&it, "ІНШЕ … 100.00 грн") + 1);
}

#[test]
fn titles_per_kind() {
    let p = profile();
    let sale = items(&sale(), &p);
    assert!(has(&sale, "ФІСКАЛЬНИЙ ЧЕК") && !has(&sale, "ВИДАТКОВИЙ ЧЕК"));
    let ret = items(&return_doc(), &p);
    assert!(has(&ret, "ВИДАТКОВИЙ ЧЕК") && !has(&ret, "ФІСКАЛЬНИЙ ЧЕК"));
    assert!(!texts(&ret).iter().any(|t| t.starts_with("ДО СПЛАТИ")));
    assert!(has(&items(&cash_advance(), &p), "ЧЕК ВИДАЧІ КОШТІВ"));
    for doc in [service_in(), service_out()] {
        let it = items(&doc, &p);
        assert!(has(&it, "С Л У Ж Б О В И Й   Ч Е К") && has(&it, "ФІСКАЛЬНИЙ ЧЕК"));
    }
    for (doc, title) in [
        (shift_open(), "ВІДКРИТТЯ ЗМІНИ ПРРО"),
        (offline_begin(), "ПОЧАТОК ПЕРЕВЕДЕННЯ ПРРО В РЕЖИМ ОФЛАЙН"),
        (offline_end(), "ЗАВЕРШЕННЯ РЕЖИМУ ОФЛАЙН"),
    ] {
        let it = items(&doc, &p);
        assert!(
            has(&it, title) && has(&it, "С Л У Ж Б О В И Й   Ч Е К"),
            "{title}"
        );
    }
    let z = items(&z_report(), &p);
    let valid = pos(&z, "ФІСКАЛЬНИЙ ЗВІТ ДІЙСНИЙ");
    assert_eq!(pos(&z, "ФІСКАЛЬНИЙ ЧЕК"), valid + 1);
    assert_eq!(pos(&z, "РЕГІСТРИ ДЕННИХ"), valid + 2);
    assert_eq!(pos(&z, "ПІДСУМКІВ ОБНУЛЕНІ"), valid + 3);
    assert!(has(&z, "Z ЗВІТ #15"));
    let x = items(&x_report(), &p);
    assert!(has(&x, "X ЗВІТ #3") && has(&x, "ЗМІНА № 15"));
    let period = items(&period_report(), &p);
    assert!(has(&period, "ПЕРІОДИЧНИЙ ЗВІТ") && has(&period, "СЛУЖБОВИЙ ЧЕК"));
    assert!(has(&period, "З № 5 … 01.12.2026") && has(&period, "ДО № 15 … 11.12.2026"));
    assert!(has(&period, "ВСЬОГО Z ЗВІТІВ … 11"));
}

#[test]
fn test_mode_replaces_the_fiscal_title_everywhere_it_is_printed() {
    let p = test_profile();
    let sale = items(&sale(), &p);
    assert!(has(&sale, "ТЕСТОВИЙ ЧЕК") && !has(&sale, "ФІСКАЛЬНИЙ ЧЕК"));
    let ret = items(&return_doc(), &p);
    assert_eq!(pos(&ret, "ТЕСТОВИЙ ЧЕК"), pos(&ret, "ВИДАТКОВИЙ ЧЕК") + 1);
    let adv = items(&cash_advance(), &p);
    assert!(has(&adv, "ТЕСТОВИЙ ЧЕК") && !has(&adv, "ЧЕК ВИДАЧІ КОШТІВ"));
    let svc = items(&service_in(), &p);
    assert!(has(&svc, "ТЕСТОВИЙ ЧЕК") && !has(&svc, "ФІСКАЛЬНИЙ ЧЕК"));
    let z = items(&z_report(), &p);
    assert!(has(&z, "ТЕСТОВИЙ ЧЕК") && has(&z, "ФІСКАЛЬНИЙ ЗВІТ ДІЙСНИЙ"));
    assert!(!has(&z, "ФІСКАЛЬНИЙ ЧЕК") && !has(&z, "РЕГІСТРИ ДЕННИХ"));
}

#[test]
fn online_and_offline_stamp_hash_line_and_qr_placement() {
    let p = profile();
    let on = items(&sale(), &p);
    let qr = on
        .iter()
        .position(|i| matches!(i, PrintItem::Qr { .. }))
        .expect("qr");
    let date = on
        .iter()
        .position(|i| matches!(i, PrintItem::Text { left, .. } if left == "05.12.2026"))
        .expect("date line");
    assert_eq!(qr, date + 1, "QR right after the date/time line");
    assert!(matches!(&on[qr + 1], PrintItem::Text { left, .. } if left == "онлайн"));
    assert!(!has(&on, HASH), "no hash line online");
    let PrintItem::Qr { content } = &on[qr] else {
        unreachable!()
    };
    assert!(!content.contains("mac="), "{content}");
    assert_eq!(Some(content.clone()), link_for(&sale(), FN));
    assert!(has(&on, "ЧЕК № 987654321"));

    let off = items(&sale_offline(), &p);
    assert_eq!(
        pos(&off, HASH),
        pos(&off, "офлайн") + 1,
        "row 32 under the mark"
    );
    assert!(has(&off, "ЧЕК № 4321.1.1234"));
    let link = link_for(&sale_offline(), FN).expect("link");
    assert!(link.contains("id=4321.1.1234&") && link.ends_with(&format!("&mac={HASH}")));

    // A service document issued offline carries the mark but no hash line.
    let begin = items(&offline_begin(), &p);
    assert!(has(&begin, "офлайн") && !has(&begin, HASH));
}

#[test]
fn qr_only_on_sale_return_and_cash_advance() {
    let p = profile();
    for (name, _, doc) in cases() {
        let qrs = items(&doc, &p)
            .iter()
            .filter(|i| matches!(i, PrintItem::Qr { .. }))
            .count();
        let wants = matches!(
            doc,
            Document::Sale { .. } | Document::Return { .. } | Document::CashAdvance { .. }
        );
        assert_eq!(qrs, usize::from(wants), "{name}");
        assert_eq!(link_for(&doc, FN).is_some(), wants, "{name}");
    }
    let adv = link_for(&cash_advance(), FN).expect("link");
    assert!(adv.contains("&sm=500.00"), "{adv}");
    let ret = link_for(&return_doc(), FN).expect("link");
    assert!(ret.contains("&sm=42.90"), "{ret}");
}

#[test]
fn tax_rows_print_rates_special_texts_and_levies() {
    let mut doc = sale();
    let row = |letter: &str, rate| TaxLine {
        kind: TaxKind::Vat,
        letter: letter.into(),
        rate,
        turnover_kop: 100,
        tax_kop: 0,
    };
    receipt_mut(&mut doc).taxes = vec![
        row("А", TaxRate::Percent("20.00".into())),
        row("Е", TaxRate::NotSubject),
        row("Є", TaxRate::WithoutVat),
        row("Ж", TaxRate::NotTaxable),
        excise(100, 5),
    ];
    let it = items(&doc, &profile());
    for line in [
        "ПДВ А=20.00% … 0.00",
        "ПДВ Е=НЕОПОД. … 0.00",
        "ПДВ Є=БЕЗ ПДВ … 0.00",
        "ПДВ Ж=НЕ ОПОДАТКОВУЄТЬСЯ … 0.00",
        "АКЦ.ПОД. Г=5.00% … 0.05",
    ] {
        assert!(has(&it, line), "{line}");
    }
    let z = items(&z_report(), &profile());
    assert!(has(&z, "ОБІГ А … 32900.00"));
    assert!(has(&z, "ОБІГ АКЦ.ПОД. Г=5.00% … 2100.00"));
    assert!(has(&z, "АКЦ.ПОД. Г=5.00% … 100.00"));
}

#[test]
fn header_prints_what_exists() {
    let mut p = profile();
    p.org_name.clear();
    p.address = "   ".into();
    p.vat_number = None;
    let it = items(&sale(), &p);
    assert_eq!(texts(&it)[0], "Магазин «Приклад»");
    assert_eq!(texts(&it)[1], "ІД 12345678");
    assert!(!texts(&it).iter().any(|t| t.starts_with("ПН")));
    let full = items(&sale(), &profile());
    assert_eq!(
        texts(&full)[..4],
        [
            "ТОВ «ВИГАДАНА КРАМНИЦЯ»",
            "Магазин «Приклад»",
            "м. Умовне, вул. Вигадана, буд. 1",
            "ПН 123456789012",
        ]
    );
}

/// The header carries one tax number: the VAT number after `ПН` when there is one, otherwise the
/// tax number after `ІД`; with neither, no line. On every document kind.
#[test]
fn the_header_carries_the_vat_number_or_the_tax_number_never_both() {
    for (vat, tax, want) in [
        (Some("123456789012"), "12345678", Some("ПН 123456789012")),
        (Some("123456789012"), "  ", Some("ПН 123456789012")),
        (None, "12345678", Some("ІД 12345678")),
        (Some("  "), "12345678", Some("ІД 12345678")),
        (None, "", None),
    ] {
        let mut p = profile();
        p.vat_number = vat.map(Into::into);
        p.tax_number = tax.into();
        for (name, _, doc) in cases() {
            let printed = texts(&items(&doc, &p));
            let numbers: Vec<&str> = printed
                .iter()
                .map(String::as_str)
                .filter(|t| t.starts_with("ПН ") || t.starts_with("ІД "))
                .collect();
            assert_eq!(
                numbers,
                want.into_iter().collect::<Vec<_>>(),
                "{name}: ПН {vat:?}, ІД {tax:?}"
            );
        }
    }
}

#[test]
fn copy_mark_and_cashier_line_are_switches() {
    let p = profile();
    let plain = items(&sale(), &p);
    assert!(!has(&plain, "КОПІЯ") && !texts(&plain).iter().any(|t| t.starts_with("КАСИР")));

    let copy = items_with(
        &sale(),
        &p,
        &LayoutOptions {
            copy: true,
            ..LayoutOptions::default()
        },
    );
    assert_eq!(pos(&copy, "КОПІЯ"), pos(&copy, "ПН 123456789012") + 1);

    let mut with_cashier = profile();
    with_cashier.show_cashier = true;
    let it = items(&sale(), &with_cashier);
    assert_eq!(
        pos(&it, "КАСИР … Тестовий Касир"),
        pos(&it, "ПН 123456789012") + 1
    );
    assert!(has(
        &items(&cash_advance(), &with_cashier),
        "КАСИР … Тестовий Касир"
    ));
    let svc = items(&service_in(), &with_cashier);
    assert!(!texts(&svc).iter().any(|t| t.starts_with("КАСИР")));
}

#[test]
fn product_line_only_when_set_and_footer_only_on_a_sale() {
    let p = profile();
    assert!(has(&items(&sale(), &p), "ПРРО «Назва продукту»"));
    assert!(has(&items(&sale(), &p), "Дякуємо за покупку!"));
    assert!(!has(&items(&return_doc(), &p), "Дякуємо за покупку!"));
    assert!(!has(&items(&z_report(), &p), "Дякуємо за покупку!"));
    let mut unnamed = profile();
    unnamed.product_line.clear();
    for (name, _, doc) in cases() {
        assert!(
            !has(&items(&doc, &unnamed), "ПРРО «Назва продукту»"),
            "{name}"
        );
    }
}

#[test]
fn comment_blocks_only_when_present() {
    let it = items(&sale_full(), &profile());
    let first_sep = it
        .iter()
        .position(|i| matches!(i, PrintItem::Separator))
        .expect("sep");
    assert!(
        matches!(&it[first_sep + 1], PrintItem::Text { left, .. } if left == "Замовлення № 15")
    );
    assert!(matches!(&it[first_sep + 2], PrintItem::Separator));
    assert!(has(&it, "Гарантія 14 днів"));
    // Without comments there is a single separator above the items.
    let plain = items(&sale(), &profile());
    let first = plain
        .iter()
        .position(|i| matches!(i, PrintItem::Separator))
        .expect("sep");
    assert!(matches!(&plain[first + 1], PrintItem::Text { left, .. } if left == "1.000 x"));
}

#[test]
fn report_blocks_follow_the_data() {
    let p = profile();
    let z = items(&z_report(), &p);
    for line in [
        "ЧЕКІВ ПРОДАЖУ … 42",
        "ГОТІВКА … 12345.67",
        " ГОТІВКА … 12345.67",
        "БЕЗГОТІВКОВА … 23456.78",
        " КАРТКА … 23456.78",
        "ОБІГ … 35802.45",
        "НЕ ОБКЛАДАЄТЬСЯ ПДВ … 2100.09",
        "ПОДАТОК … 5635.83",
        "ЗАГ. СУМА … 35802.45",
        "ЗАОК. В МЕНШИЙ БІК … 0.12",
        "ЗАОК. В БІЛЬШИЙ БІК … 0.03",
        "ПОВЕРНЕНІ",
        "ЧЕКІВ ПОВЕРНЕННЯ … 2",
        "СЛУЖБОВЕ ВНЕСЕННЯ … 1000.00",
        "СЛУЖБОВА ВИДАЧА … 250.50",
        "ГОТІВКА У СЕЙФІ … 13095.17",
        "СУМА ПО ВИДАЧІ КОШТІВ ЕПЗ … 1500.00",
        "КІЛЬКІСТЬ ОПЕРАЦІЙ З ВИДАЧІ КОШТІВ ЕПЗ … 3",
        "987654399",
        "онлайн",
    ] {
        assert!(has(&z, line), "{line}");
    }

    let mut lean = z_report();
    if let Document::ZReport { report, .. } = &mut lean {
        report.returns = None;
        report.advances = None;
        report.cash_in_safe_kop = None;
        report.sales.rounding_down_kop = None;
        report.sales.rounding_up_kop = None;
    }
    let it = items(&lean, &p);
    for absent in [
        "ПОВЕРНЕНІ",
        "ЧЕКІВ ПОВЕРНЕННЯ … 2",
        "ГОТІВКА У СЕЙФІ … 13095.17",
    ] {
        assert!(!has(&it, absent), "{absent}");
    }
    assert!(!texts(&it)
        .iter()
        .any(|t| t.contains("ЕПЗ") || t.starts_with("ЗАОК.")));

    // X: no number line, no online/offline mark; number optional.
    let x = items(&x_report(), &p);
    assert!(!has(&x, "онлайн") && !has(&x, "офлайн"));
    let unnumbered = Document::XReport {
        at: at(),
        x_number: None,
        shift_number: None,
        report: shift_report(),
    };
    let it = items(&unnumbered, &p);
    assert!(has(&it, "X ЗВІТ") && !texts(&it).iter().any(|t| t.starts_with("ЗМІНА")));

    // The period report has no receipt counts and no service cash.
    let period = items(&period_report(), &p);
    assert!(!texts(&period).iter().any(|t| t.starts_with("ЧЕКІВ")));
    assert!(!texts(&period).iter().any(|t| t.starts_with("СЛУЖБОВЕ")));
    assert!(has(&period, "01.12.2026 - 11.12.2026"));
    assert!(has(&period, "КІЛЬКІСТЬ ОПЕРАЦІЙ З ВИДАЧІ КОШТІВ ЕПЗ … 3"));
}

/// The printed lines of a report, spaces collapsed.
fn printed(doc: &Document, w: Width) -> Vec<String> {
    render_text(&items(doc, &profile()), w)
        .iter()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect()
}

/// The turnover not subject to VAT stands between the last tax row and `ПОДАТОК`, in the sales
/// and in the returns, on Z, X and the period report, on both papers — 0.00 too.
#[test]
fn the_turnover_not_subject_to_vat_prints_before_the_tax_total_also_when_zero() {
    let with = |mut doc: Document, sales: i64, returns: i64| {
        let (s, r) = match &mut doc {
            Document::ZReport { report, .. } | Document::XReport { report, .. } => {
                (&mut report.sales, &mut report.returns)
            }
            Document::PeriodReport { report, .. } => (&mut report.sales, &mut report.returns),
            _ => panic!("not a report"),
        };
        s.not_subject_to_vat_kop = sales;
        r.as_mut().expect("returns").not_subject_to_vat_kop = returns;
        doc
    };
    for doc in [z_report(), x_report(), period_report()] {
        for w in [Width::PAPER_58, Width::PAPER_80] {
            for (sales, returns, said) in [(0, 0, ["0.00", "0.00"]), (4210, 55, ["42.10", "0.55"])]
            {
                let lines = printed(&with(doc.clone(), sales, returns), w);
                let at: Vec<usize> = (0..lines.len())
                    .filter(|&i| lines[i].starts_with("НЕ ОБКЛАДАЄТЬСЯ ПДВ"))
                    .collect();
                assert_eq!(at.len(), 2, "sales and returns: {lines:#?}");
                let block = |i: usize| (&lines[i - 1][..], &lines[i][..], &lines[i + 1][..]);
                assert_eq!(
                    block(at[0]),
                    (
                        "АКЦ.ПОД. Г=5.00% 100.00",
                        &format!("НЕ ОБКЛАДАЄТЬСЯ ПДВ {}", said[0])[..],
                        "ПОДАТОК 5635.83"
                    )
                );
                assert_eq!(
                    block(at[1]),
                    (
                        "ПДВ А=20.00% 14.30",
                        &format!("НЕ ОБКЛАДАЄТЬСЯ ПДВ {}", said[1])[..],
                        "ПОДАТОК 14.30"
                    )
                );
            }
        }
    }
}

/// The two counts carry their own words, each in its own section, on both papers.
#[test]
fn the_sale_and_the_return_counts_are_named_apart() {
    for doc in [z_report(), x_report()] {
        for w in [Width::PAPER_58, Width::PAPER_80] {
            let lines = printed(&doc, w);
            let at = |text: &str| {
                let found: Vec<usize> = (0..lines.len()).filter(|&i| lines[i] == text).collect();
                assert_eq!(found.len(), 1, "`{text}`: {lines:#?}");
                found[0]
            };
            let returns = at("ПОВЕРНЕНІ");
            assert!(at("ЧЕКІВ ПРОДАЖУ 42") < returns);
            assert_eq!(at("ЧЕКІВ ПОВЕРНЕННЯ 2"), returns + 1);
        }
    }
}

/// The period report says the total of the returns whatever it is: with none, the heading and
/// 0.00, nothing else of the block. A Z and an X of a shift without returns have no block.
#[test]
fn a_period_report_without_returns_prints_their_zero_total_a_z_and_an_x_do_not() {
    let mut period = period_report();
    if let Document::PeriodReport { report, .. } = &mut period {
        report.returns = None;
    }
    for w in [Width::PAPER_58, Width::PAPER_80] {
        let lines = printed(&period, w);
        let at = lines
            .iter()
            .position(|l| l == "ПОВЕРНЕНІ")
            .unwrap_or_else(|| panic!("the heading: {lines:#?}"));
        let rule = "-".repeat(w.chars());
        assert_eq!(
            lines[at - 1..at + 3],
            [
                rule.as_str(),
                "ПОВЕРНЕНІ",
                "ЗАГ. СУМА 0.00",
                rule.as_str(),
            ],
            "{lines:#?}"
        );
        assert!(
            lines[at + 3].starts_with("СУМА ПО ВИДАЧІ"),
            "what follows the block: {lines:#?}"
        );
        // With returns there is the block once, not the zero total beside it.
        let full = printed(&period_report(), w);
        assert_eq!(full.iter().filter(|l| *l == "ПОВЕРНЕНІ").count(), 1);
        assert!(full.contains(&"ЗАГ. СУМА 85.80".to_string()));
        assert!(!full.contains(&"ЗАГ. СУМА 0.00".to_string()));
    }
    for mut doc in [z_report(), x_report()] {
        if let Document::ZReport { report, .. } | Document::XReport { report, .. } = &mut doc {
            report.returns = None;
        }
        assert!(!has(&items(&doc, &profile()), "ПОВЕРНЕНІ"));
    }
}

#[test]
fn feed_and_cut_follow_the_options() {
    let it = items(&sale(), &profile());
    assert_eq!(
        it[it.len() - 2..],
        [PrintItem::Feed { lines: 3 }, PrintItem::Cut]
    );
    let bare = items_with(
        &sale(),
        &profile(),
        &LayoutOptions {
            feed_lines: 0,
            cut: false,
            ..LayoutOptions::default()
        },
    );
    assert!(!bare
        .iter()
        .any(|i| matches!(i, PrintItem::Feed { .. } | PrintItem::Cut)));
}

#[test]
fn refusals_name_the_missing_requisite() {
    let p = profile();
    let opts = LayoutOptions::default();

    let mut doc = sale_offline();
    stamp_mut(&mut doc).doc_hash_hex = None;
    let err = layout(&doc, &p, &opts).expect_err("offline receipt without hash");
    assert_eq!(err, LayoutError::OfflineWithoutHash);
    assert_eq!(err.code(), "offline_without_hash");
    // A service document issued offline prints no hash line, so it needs none.
    let mut begin = offline_begin();
    stamp_mut(&mut begin).doc_hash_hex = None;
    assert!(layout(&begin, &p, &opts).is_ok());

    let mut doc = sale();
    stamp_mut(&mut doc).doc_hash_hex = Some(HASH.to_uppercase());
    assert_eq!(layout(&doc, &p, &opts), Err(LayoutError::BadHash));
    stamp_mut(&mut doc).doc_hash_hex = Some(HASH[..63].into());
    assert_eq!(layout(&doc, &p, &opts), Err(LayoutError::BadHash));

    let mut doc = sale();
    stamp_mut(&mut doc).number = DocNumber::Online("  ".into());
    assert_eq!(layout(&doc, &p, &opts), Err(LayoutError::EmptyNumber));

    let mut doc = service_in();
    stamp_mut(&mut doc).issued_at.month = 13;
    assert_eq!(layout(&doc, &p, &opts), Err(LayoutError::BadDateTime));

    let x = Document::XReport {
        at: LocalDateTime { hour: 24, ..at() },
        x_number: None,
        shift_number: None,
        report: shift_report(),
    };
    assert_eq!(layout(&x, &p, &opts), Err(LayoutError::BadDateTime));
    assert_eq!(LayoutError::BadDateTime.to_string(), "bad_date_time");
}

/// Row 8 (operator, 2026-12-13): an item's barcode, labelled `ШК`, right after the UKTZED code
/// (row 7) — in its place when the item has none — then the article code, then the excise
/// stamps (row 9), then the name. All four combinations, in the items and as printed on 58 mm
/// and 80 mm. (The name predates the operator's placement decision — the barcode is now BEFORE
/// the article code; it is kept so the test inventory does not change.)
#[test]
fn barcode_line_is_labelled_shk_after_the_article_code_and_before_the_excise_stamp() {
    let it = items(&sale_barcode(), &profile());
    let qty = pos(&it, "1.000 x … 210.00");
    assert_eq!(pos(&it, "2204219300"), qty + 1, "row 7: UKTZED");
    assert_eq!(
        pos(&it, "ШК 4820000000017"),
        qty + 2,
        "row 8: the barcode, right after UKTZED"
    );
    assert_eq!(
        pos(&it, "2001"),
        qty + 3,
        "the article code, after the barcode"
    );
    assert_eq!(pos(&it, "А.М. АБВГ123456"), qty + 4, "row 9: the stamp");
    assert_eq!(
        pos(&it, "Вино столове біле сухе 0,75 л … 210.00 АГ"),
        qty + 5
    );
    // No UKTZED: the barcode stands in its place, the article code follows it.
    let bread = pos(&it, "1.000 x … 28.50");
    assert_eq!(pos(&it, "ШК 4820000000024"), bread + 1);
    assert_eq!(pos(&it, "1001"), bread + 2);
    assert_eq!(
        pos(&it, "Хліб «Київський» житній, м’який … 28.50 А"),
        bread + 3
    );

    /// The `n` printed lines after an item's quantity line, spaces collapsed.
    fn after_qty(doc: &Document, w: Width, qty: &str, n: usize) -> Vec<String> {
        let lines: Vec<String> = render_text(&items(doc, &profile()), w)
            .iter()
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        let at = lines
            .iter()
            .position(|l| l == qty)
            .unwrap_or_else(|| panic!("`{qty}` at {}: {lines:#?}", w.chars()));
        lines[at + 1..at + 1 + n].to_vec()
    }
    for w in [Width::PAPER_58, Width::PAPER_80] {
        let c = w.chars();
        assert_eq!(
            after_qty(&sale_barcode(), w, "1.000 x 210.00", 4),
            ["2204219300", "ШК 4820000000017", "2001", "А.М. АБВГ123456"],
            "{c}: UKTZED + barcode + article code"
        );
        assert_eq!(
            after_qty(&sale_barcode(), w, "1.000 x 28.50", 2),
            ["ШК 4820000000024", "1001"],
            "{c}: barcode + article code, no UKTZED"
        );
        assert_eq!(
            after_qty(&sale_full(), w, "1.000 x 210.00", 3),
            ["2204219300", "2001", "А.М. АБВГ123456"],
            "{c}: UKTZED + article code, no barcode (as before)"
        );
        assert_eq!(
            after_qty(&sale_full(), w, "1.000 x 250.00", 1),
            ["3001"],
            "{c}: article code only (as before)"
        );
    }
}

/// The barcode is a plain flush-left line, the same kind of item as the UKTZED code — in the
/// typed items and in their JSON (the print block's `items`).
#[test]
fn the_barcode_is_a_plain_left_line_like_the_uktzed_code_also_in_json() {
    let it = items(&sale_barcode(), &profile());
    let find = |text: &str| {
        it.iter()
            .find(|i| matches!(i, PrintItem::Text { left, .. } if left == text))
            .cloned()
            .unwrap_or_else(|| panic!("`{text}` not found in {:#?}", texts(&it)))
    };
    let plain_left = |text: &str| PrintItem::Text {
        left: text.into(),
        right: None,
        align: prro_print::Align::Left,
        bold: false,
        wide: false,
    };
    assert_eq!(find("2204219300"), plain_left("2204219300"));
    assert_eq!(find("ШК 4820000000017"), plain_left("ШК 4820000000017"));
    assert_eq!(
        serde_json::to_value(find("ШК 4820000000017")).expect("json"),
        serde_json::json!({"t":"text","left":"ШК 4820000000017","right":null,"align":"left","bold":false,"wide":false})
    );
}

/// No barcode, no line: every fixture without one prints no `ШК`, nor does a blank barcode; and
/// the barcodes add exactly their own lines — taking them away gives the items without them.
#[test]
fn no_barcode_line_when_the_item_has_none_or_a_blank_one() {
    let shk = |it: &[PrintItem]| texts(it).iter().filter(|t| t.starts_with("ШК")).count();
    for (name, p, doc) in cases() {
        if name != "sale_barcode" {
            assert_eq!(shk(&items(&doc, &p)), 0, "{name}");
        }
    }
    let with = items(&sale_barcode(), &profile());
    assert_eq!(shk(&with), 3);

    let mut blank = sale_barcode();
    for l in &mut receipt_mut(&mut blank).lines {
        l.barcode = Some("   ".into());
    }
    let mut none = sale_barcode();
    for l in &mut receipt_mut(&mut none).lines {
        l.barcode = None;
    }
    let without = items(&none, &profile());
    assert_eq!(
        items(&blank, &profile()),
        without,
        "a blank barcode is none"
    );
    let stripped: Vec<PrintItem> = with
        .into_iter()
        .filter(|i| !matches!(i, PrintItem::Text { left, .. } if left.starts_with("ШК ")))
        .collect();
    assert_eq!(without, stripped);
}

/// A barcode that does not fit wraps like an excise stamp: the label on its own line, the value
/// hard-broken at the width, nothing cut off — on 58 mm and on 80 mm. A 13-digit one fits.
#[test]
fn a_long_barcode_wraps_label_first_on_both_papers_and_a_short_one_fits() {
    let it = items(&sale_barcode(), &profile());
    let long = long_barcode();
    let at58 = render_text(&it, Width::PAPER_58);
    let first = at58
        .iter()
        .position(|l| l.trim_end() == "ШК")
        .expect("label on its own line before the hard-broken value");
    assert_eq!(at58[first + 1], long[..29]);
    assert_eq!(at58[first + 2], long[29..58]);
    assert_eq!(at58[first + 3].trim_end(), &long[58..]);
    let at80 = render_text(&it, Width::PAPER_80);
    let first = at80
        .iter()
        .position(|l| l.trim_end() == "ШК")
        .expect("label on its own line before the hard-broken value");
    assert_eq!(at80[first + 1], long[..40]);
    assert_eq!(at80[first + 2].trim_end(), &long[40..]);
    for (lines, w) in [(&at58, 29), (&at80, 40)] {
        assert!(
            lines.iter().any(|l| l.trim_end() == "ШК 4820000000017"),
            "{w}: {lines:#?}"
        );
    }
}

/// A return (ФКЧ-2) and an offline receipt lay their items out the same way: the barcode line
/// is there too, on both papers.
#[test]
fn a_return_and_an_offline_receipt_print_the_barcode_too() {
    let mut ret = return_doc();
    receipt_mut(&mut ret).lines[0].barcode = Some(BREAD_BARCODE.into());
    let it = items(&ret, &profile());
    let qty = pos(&it, "1.000 x … 42.90");
    assert_eq!(pos(&it, "ШК 4820000000024"), qty + 1);
    assert_eq!(
        pos(&it, "Молоко пастеризоване 2,5% 900 г … 42.90 А"),
        qty + 2
    );
    assert!(has(&it, "ВИДАТКОВИЙ ЧЕК"));

    let mut off = sale_offline();
    receipt_mut(&mut off).lines[1].barcode = Some("4820000000031".into());
    let it = items(&off, &profile());
    let qty = pos(&it, "2.000 x … 42.90");
    assert_eq!(pos(&it, "ШК 4820000000031"), qty + 1);
    assert!(has(&it, "офлайн"));

    for (doc, code) in [(&ret, BREAD_BARCODE), (&off, "4820000000031")] {
        let it = items(doc, &profile());
        for w in [Width::PAPER_58, Width::PAPER_80] {
            let want = format!("ШК {code}");
            assert!(
                render_text(&it, w).iter().any(|l| l.trim_end() == want),
                "{want} at {}",
                w.chars()
            );
        }
    }
}

#[test]
fn offline_hash_wraps_to_three_lines_at_29_characters() {
    let it = items(&sale_offline(), &profile());
    let lines = render_text(&it, Width::PAPER_58);
    let first = lines
        .iter()
        .position(|l| l == &HASH[..29])
        .expect("first hash line");
    assert_eq!(lines[first + 1], HASH[29..58]);
    assert_eq!(lines[first + 2].trim(), &HASH[58..]);
}
