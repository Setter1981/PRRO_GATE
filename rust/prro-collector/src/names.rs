//! How a register, a shop, a business and a chain are written in every text — the reports,
//! the alerts, the pages — and how registers are grouped: chain → business → shop → register.
//!
//! A register is `<shop name>, <address shortened> · каса <fiscal number>`; without the shop's
//! name, its address; without either, the fiscal number alone; from a gateway that sent no
//! number, its ordinal. A business is `<name> (<tax number>)`. A chain is set by hand on the
//! collector (`prro-collector set-chain`) for a tax number. A register whose gateway did not
//! send its tax number cannot be placed under a business: it stays under its installation.

use std::collections::BTreeMap;

/// Longest shop / business name in a text (characters).
pub const NAME_CHARS: usize = 40;
/// Longest shortened address in a text (characters).
pub const ADDRESS_CHARS: usize = 40;

/// `s` as one line (white space and control characters → one space), cut at `max` characters
/// with an ellipsis; empty — nothing.
pub fn one_line(s: &str, max: usize) -> Option<String> {
    let line = s
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= max {
        return Some(line);
    }
    let cut: String = line.chars().take(max.saturating_sub(1)).collect();
    Some(format!("{}…", cut.trim_end()))
}

/// An address without what every address here shares — a leading postal code and the
/// country — as one line, cut at [`ADDRESS_CHARS`].
pub fn short_address(address: &str) -> Option<String> {
    let parts: Vec<&str> = address
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .filter(|p| !(p.len() == 5 && p.bytes().all(|b| b.is_ascii_digit())))
        .filter(|p| !p.eq_ignore_ascii_case("україна") && *p != "Україна")
        .collect();
    one_line(&parts.join(", "), ADDRESS_CHARS)
}

/// `<shop name>, <address shortened>`, or the one of them that is there.
pub fn shop_title(point_name: Option<&str>, address: Option<&str>) -> Option<String> {
    let name = point_name.and_then(|n| one_line(n, NAME_CHARS));
    let addr = address.and_then(short_address);
    match (name, addr) {
        (Some(n), Some(a)) => Some(format!("{n}, {a}")),
        (Some(n), None) => Some(n),
        (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

/// An installation id's first 8 characters — the last resort of [`pc_name`].
pub fn short_id(install_id: &str) -> String {
    install_id.chars().take(8).collect()
}

/// How a PC (an installation) is named everywhere — pages, reports, alerts: the label set on
/// the collector, else the host name the gateway sent (`host_json.hostname`, level 2), else
/// the id's first 8 characters. Never the bare 32-digit id.
pub fn pc_name(label: Option<&str>, host_json: Option<&str>, install_id: &str) -> String {
    label
        .and_then(|l| one_line(l, NAME_CHARS))
        .or_else(|| {
            host_json
                .and_then(|h| serde_json::from_str::<serde_json::Value>(h).ok())
                .and_then(|v| {
                    v.get("hostname")
                        .and_then(|h| h.as_str())
                        .and_then(|h| one_line(h, NAME_CHARS))
                })
        })
        .unwrap_or_else(|| short_id(install_id))
}

/// `каса <fiscal number>`, or `каса №<ordinal>` from a gateway that sent no number.
pub fn register_short(fiscal_number: Option<&str>, ordinal: i64) -> String {
    match fiscal_number.map(str::trim).filter(|f| !f.is_empty()) {
        Some(f) => format!("каса {f}"),
        None => format!("каса №{ordinal}"),
    }
}

/// How a register is written: `<shop name>, <address shortened> · каса <fiscal number>`.
pub fn register_title(
    point_name: Option<&str>,
    address: Option<&str>,
    fiscal_number: Option<&str>,
    ordinal: i64,
) -> String {
    let reg = register_short(fiscal_number, ordinal);
    match shop_title(point_name, address) {
        Some(shop) => format!("{shop} · {reg}"),
        None => reg,
    }
}

/// `<business name> (<tax number>)`, or `підприємство <tax number>` without a name.
pub fn business_title(org_name: Option<&str>, tax_number: &str) -> String {
    match org_name.and_then(|n| one_line(n, NAME_CHARS)) {
        Some(n) => format!("{n} ({tax_number})"),
        None => format!("підприємство {tax_number}"),
    }
}

/// `1 каса`, `3 каси`, `5 кас`.
pub fn registers_word(n: usize) -> String {
    let w = match (n % 10, n % 100) {
        (1, r) if r != 11 => "каса",
        (2..=4, r) if !(12..=14).contains(&r) => "каси",
        _ => "кас",
    };
    format!("{n} {w}")
}

/// Where a register belongs in the grouping, and how it is named.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Place {
    /// The chain set by hand for the tax number.
    pub chain: Option<String>,
    pub tax_number: Option<String>,
    pub org_name: Option<String>,
    pub point_name: Option<String>,
    pub address: Option<String>,
    pub fiscal_number: Option<String>,
    pub ordinal: i64,
    /// The installation's name (label, host name or the id's first characters) — the heading
    /// of a register without a tax number.
    pub installation: String,
}

impl Place {
    pub fn title(&self) -> String {
        register_title(
            self.point_name.as_deref(),
            self.address.as_deref(),
            self.fiscal_number.as_deref(),
            self.ordinal,
        )
    }

    fn short(&self) -> String {
        register_short(self.fiscal_number.as_deref(), self.ordinal)
    }
}

/// One register to show: its place and what to say about it (`None` — nothing: it is only
/// counted, «ще N кас без зауважень»).
pub type Item = (Place, Option<String>);

#[derive(Default)]
struct Shop {
    said: Vec<(String, String)>,
    quiet: usize,
}

fn shop_lines(shops: &BTreeMap<String, Shop>, out: &mut Vec<String>) {
    for (title, shop) in shops {
        if shop.said.is_empty() {
            out.push(format!(
                "◦ {title}: {} без зауважень",
                registers_word(shop.quiet)
            ));
            continue;
        }
        out.push(format!("◦ {title}"));
        let mut said = shop.said.clone();
        said.sort();
        for (reg, what) in said {
            out.push(format!("  · {reg}: {what}"));
        }
        if shop.quiet > 0 {
            out.push(format!("  ще {} без зауважень", registers_word(shop.quiet)));
        }
    }
}

/// The registers grouped chain → business → shop → register, as blocks of lines — one block
/// per business (the chain's heading leads its first business), then one per installation for
/// the registers without a tax number. A business or shop with nothing to say is one line.
/// When some businesses have a chain and some do not, the latter come under «■ Без мережі».
pub fn grouped(items: &[Item]) -> Vec<String> {
    type Shops = BTreeMap<String, Shop>;
    // (chain, business title) → shops; installation → shops (registers without a tax number).
    let mut businesses: BTreeMap<(Option<String>, String), Shops> = BTreeMap::new();
    let mut unplaced: BTreeMap<String, Shops> = BTreeMap::new();
    for (p, what) in items {
        let shops = match p
            .tax_number
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            Some(t) => businesses
                .entry((
                    p.chain.clone().filter(|c| !c.trim().is_empty()),
                    business_title(p.org_name.as_deref(), t),
                ))
                .or_default(),
            None => unplaced.entry(p.installation.clone()).or_default(),
        };
        let shop_key = shop_title(p.point_name.as_deref(), p.address.as_deref())
            .unwrap_or_else(|| "точка без назви".to_string());
        let shop = shops.entry(shop_key).or_default();
        match what {
            Some(w) => shop.said.push((p.short(), w.clone())),
            None => shop.quiet += 1,
        }
    }
    let any_chain = businesses.keys().any(|(c, _)| c.is_some());
    let any_free = businesses.keys().any(|(c, _)| c.is_none());
    // Chained businesses first (by chain), then the ones without a chain.
    let mut order: Vec<(&(Option<String>, String), &Shops)> = businesses.iter().collect();
    order.sort_by(|a, b| {
        (a.0 .0.is_none(), &a.0 .0, &a.0 .1).cmp(&(b.0 .0.is_none(), &b.0 .0, &b.0 .1))
    });
    let mut blocks = Vec::new();
    let mut last_chain: Option<Option<String>> = None;
    for ((chain, business), shops) in order {
        let mut lines = Vec::new();
        if last_chain.as_ref() != Some(chain) {
            match chain {
                Some(c) => lines.push(format!("■ Мережа «{c}»")),
                None if any_chain && any_free => lines.push("■ Без мережі".to_string()),
                None => {}
            }
            last_chain = Some(chain.clone());
        }
        let quiet_only = shops.values().all(|s| s.said.is_empty());
        if quiet_only {
            let n: usize = shops.values().map(|s| s.quiet).sum();
            lines.push(format!("▪ {business}: {} без зауважень", registers_word(n)));
        } else {
            lines.push(format!("▪ {business}"));
            shop_lines(shops, &mut lines);
        }
        blocks.push(lines.join("\n"));
    }
    for (installation, shops) in &unplaced {
        let mut lines = vec![format!(
            "▪ ПК {installation} (каси без податкового номера — шлюз старої версії)"
        )];
        shop_lines(shops, &mut lines);
        blocks.push(lines.join("\n"));
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_register_is_written_shop_address_number_with_each_fallback() {
        let t = register_title;
        assert_eq!(
            t(
                Some("Кава на розі"),
                Some("01001, Україна, м. Київ, вул. Тиха, 1"),
                Some("4000000001"),
                3
            ),
            "Кава на розі, м. Київ, вул. Тиха, 1 · каса 4000000001"
        );
        assert_eq!(
            t(None, Some("м. Львів, пл. Ринок, 2"), Some("4000000002"), 1),
            "м. Львів, пл. Ринок, 2 · каса 4000000002"
        );
        assert_eq!(
            t(Some("Кава"), None, Some("4000000003"), 1),
            "Кава · каса 4000000003"
        );
        assert_eq!(t(None, None, Some("4000000004"), 2), "каса 4000000004");
        assert_eq!(t(None, None, Some("  "), 6), "каса №6");
        assert_eq!(t(None, None, None, 6), "каса №6");
    }

    #[test]
    fn a_pc_is_its_label_else_its_host_name_else_the_ids_first_8_characters() {
        let id = "0123456789abcdef0123456789abcdef";
        let host = r#"{"os_family":"windows","hostname":"KASA-2"}"#;
        assert_eq!(pc_name(Some("Кава-ПК"), Some(host), id), "Кава-ПК");
        assert_eq!(pc_name(Some("  "), Some(host), id), "KASA-2");
        assert_eq!(pc_name(None, Some(host), id), "KASA-2");
        for no_name in [
            None,
            Some(r#"{"hostname":null}"#),
            Some(r#"{"hostname":" "}"#),
            Some("not json"),
        ] {
            assert_eq!(pc_name(None, no_name, id), "01234567", "{no_name:?}");
        }
    }

    #[test]
    fn long_names_are_cut_with_an_ellipsis_and_stay_on_one_line() {
        let long = "Дуже довга назва\nторгової точки ".repeat(5);
        let title = register_title(
            Some(&long),
            Some(&"вул. Довга, ".repeat(10)),
            Some("4000000001"),
            1,
        );
        assert!(!title.contains('\n'), "{title}");
        let (shop, reg) = title.split_once(" · ").unwrap();
        assert_eq!(reg, "каса 4000000001");
        let (name, addr) = shop.split_once(", ").unwrap();
        assert!(
            name.ends_with('…') && name.chars().count() == NAME_CHARS,
            "{name}"
        );
        assert!(
            addr.ends_with('…') && addr.chars().count() <= ADDRESS_CHARS,
            "{addr}"
        );
        assert_eq!(one_line("  \t ", 10), None);
        assert_eq!(one_line("коротко", 10).as_deref(), Some("коротко"));
        assert_eq!(
            business_title(Some("ТОВ Ромашка"), "12345678"),
            "ТОВ Ромашка (12345678)"
        );
        assert_eq!(business_title(None, "12345678"), "підприємство 12345678");
        assert_eq!(registers_word(1), "1 каса");
        assert_eq!(registers_word(3), "3 каси");
        assert_eq!(registers_word(5), "5 кас");
        assert_eq!(registers_word(11), "11 кас");
        assert_eq!(registers_word(21), "21 каса");
        assert_eq!(registers_word(12), "12 кас");
    }

    fn place(chain: Option<&str>, tax: Option<&str>, shop: &str, fiscal: &str) -> Place {
        Place {
            chain: chain.map(str::to_string),
            tax_number: tax.map(str::to_string),
            org_name: tax.map(|t| format!("ТОВ {t}")),
            point_name: Some(shop.to_string()),
            address: None,
            fiscal_number: Some(fiscal.to_string()),
            ordinal: 1,
            installation: "ПК-1".into(),
        }
    }

    #[test]
    fn registers_group_business_shop_register_and_quiet_ones_are_counted() {
        let items = vec![
            (
                place(None, Some("12345678"), "Кава", "4000000001"),
                Some("зупинена".into()),
            ),
            (place(None, Some("12345678"), "Кава", "4000000002"), None),
            (place(None, Some("12345678"), "Кава", "4000000003"), None),
            (place(None, Some("12345678"), "Чай", "4000000004"), None),
            (place(None, Some("87654321"), "Хліб", "4000000005"), None),
            (
                place(None, None, "Сир", "4000000006"),
                Some("утримано документів: 1".into()),
            ),
        ];
        assert_eq!(
            grouped(&items),
            [
                "▪ ТОВ 12345678 (12345678)\n◦ Кава\n  · каса 4000000001: зупинена\n  ще 2 каси без зауважень\n◦ Чай: 1 каса без зауважень",
                "▪ ТОВ 87654321 (87654321): 1 каса без зауважень",
                "▪ ПК ПК-1 (каси без податкового номера — шлюз старої версії)\n◦ Сир\n  · каса 4000000006: утримано документів: 1",
            ]
        );
    }

    #[test]
    fn a_chain_leads_its_businesses_and_the_rest_come_under_no_chain() {
        let items = vec![
            (
                place(Some("Кавова мережа"), Some("22222222"), "Б", "4000000002"),
                None,
            ),
            (
                place(Some("Кавова мережа"), Some("11111111"), "А", "4000000001"),
                Some("офлайн".into()),
            ),
            (place(None, Some("33333333"), "В", "4000000003"), None),
        ];
        assert_eq!(
            grouped(&items),
            [
                "■ Мережа «Кавова мережа»\n▪ ТОВ 11111111 (11111111)\n◦ А\n  · каса 4000000001: офлайн",
                "▪ ТОВ 22222222 (22222222): 1 каса без зауважень",
                "■ Без мережі\n▪ ТОВ 33333333 (33333333): 1 каса без зауважень",
            ]
        );
        // Only chains, or only businesses without one: no «Без мережі» heading.
        let only_free = vec![(place(None, Some("33333333"), "В", "4000000003"), None)];
        assert_eq!(
            grouped(&only_free),
            ["▪ ТОВ 33333333 (33333333): 1 каса без зауважень"]
        );
    }
}
