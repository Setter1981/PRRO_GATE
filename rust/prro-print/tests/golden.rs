//! Golden receipts: every document kind at the two paper presets (58 mm / 29 characters,
//! 80 mm / 40 characters) and one narrow width (18, the incumbent's minimum `ExportLength`),
//! each in its own readable file under `tests/golden/`.
//!
//! File format, so a reviewer can read a receipt as text: each rendered line between `|`
//! bars (the bars show the width and survive editors that strip trailing spaces), ` *` after
//! a line flagged bold, and `[QR <link>]` / `[FEED n]` / `[CUT]` where the non-text items sit.
//!
//! A mismatch prints a line diff (`-` golden, `+` actual). To (re)write the files after an
//! intended change: `PRRO_PRINT_BLESS=1 cargo test -p prro-print --test golden`, then read
//! the diff in review.

mod support;

use std::path::PathBuf;

use prro_print::{layout, render_item, render_text, LayoutOptions, PrintItem, Width};

const WIDTHS: [(&str, Width); 3] = [
    ("58mm", Width::PAPER_58),
    ("80mm", Width::PAPER_80),
    (
        "w18",
        match Width::new(18) {
            Some(w) => w,
            None => panic!("18 is in range"),
        },
    ),
];

/// The readable view of a laid-out document.
fn golden_view(title: &str, items: &[PrintItem], width: Width) -> String {
    let mut s = format!(
        "# {title}, {} characters per line; ` *` = bold; [..] = a non-text item\n",
        width.chars()
    );
    for item in items {
        match item {
            PrintItem::Qr { content } => s.push_str(&format!("[QR {content}]\n")),
            PrintItem::Feed { lines } => s.push_str(&format!("[FEED {lines}]\n")),
            PrintItem::Cut => s.push_str("[CUT]\n"),
            PrintItem::Text { bold, .. } => {
                for line in render_item(item, width) {
                    let mark = if *bold { " *" } else { "" };
                    s.push_str(&format!("|{line}|{mark}\n"));
                }
            }
            PrintItem::Separator => {
                for line in render_item(item, width) {
                    s.push_str(&format!("|{line}|\n"));
                }
            }
        }
    }
    s
}

/// Line diff by longest common subsequence: ` ` same, `-` only in the golden, `+` only in the
/// actual output.
fn line_diff(expected: &str, actual: &str) -> String {
    let a: Vec<&str> = expected.lines().collect();
    let b: Vec<&str> = actual.lines().collect();
    let (n, m) = (a.len(), b.len());
    let mut t = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            t[i][j] = if a[i] == b[j] {
                t[i + 1][j + 1] + 1
            } else {
                t[i + 1][j].max(t[i][j + 1])
            };
        }
    }
    let mut out = String::from("--- golden\n+++ actual\n");
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            out.push_str(&format!("  {}\n", a[i]));
            i += 1;
            j += 1;
        } else if j == m || (i < n && t[i + 1][j] >= t[i][j + 1]) {
            out.push_str(&format!("- {}\n", a[i]));
            i += 1;
        } else {
            out.push_str(&format!("+ {}\n", b[j]));
            j += 1;
        }
    }
    out
}

fn golden_path(stem: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
        .join(format!("{stem}.txt"))
}

fn check_case(name: &str) {
    let (_, profile, doc) = support::cases()
        .into_iter()
        .find(|(n, _, _)| *n == name)
        .unwrap_or_else(|| panic!("no fixture `{name}`"));
    let items = layout(&doc, &profile, &LayoutOptions::default())
        .unwrap_or_else(|e| panic!("{name}: layout refused: {e}"));
    let bless = std::env::var_os("PRRO_PRINT_BLESS").is_some();
    let mut failures = Vec::new();
    for (suffix, width) in WIDTHS {
        let stem = format!("{name}_{suffix}");
        let actual = golden_view(&stem, &items, width);
        // The readable view and the plain renderer must agree line for line.
        let framed: Vec<String> = render_text(&items, width)
            .into_iter()
            .map(|l| format!("|{l}|"))
            .collect();
        let from_view: Vec<String> = actual
            .lines()
            .filter(|l| l.starts_with('|'))
            .map(|l| l.trim_end_matches(" *").to_string())
            .collect();
        assert_eq!(framed, from_view, "{stem}: view and render_text disagree");

        let path = golden_path(&stem);
        if bless {
            std::fs::create_dir_all(path.parent().expect("golden dir")).expect("mkdir golden");
            std::fs::write(&path, &actual).expect("write golden");
            continue;
        }
        match std::fs::read_to_string(&path) {
            Err(_) => failures.push(format!(
                "{stem}: no golden file {} (PRRO_PRINT_BLESS=1 writes it); actual:\n{actual}",
                path.display()
            )),
            Ok(expected) => {
                let expected = expected.replace("\r\n", "\n");
                if expected != actual {
                    failures.push(format!(
                        "{stem}: golden mismatch\n{}",
                        line_diff(&expected, &actual)
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

macro_rules! golden {
    ($($test:ident => $name:literal),* $(,)?) => {
        $(#[test] fn $test() { check_case($name); })*
        #[test]
        fn every_fixture_has_a_golden_test() {
            let tested = [$($name),*];
            for (name, _, _) in support::cases() {
                assert!(tested.contains(&name), "fixture `{name}` has no golden test");
            }
        }
    };
}

golden! {
    golden_sale => "sale",
    golden_sale_full => "sale_full",
    golden_sale_barcode => "sale_barcode",
    golden_sale_offline => "sale_offline",
    golden_sale_test => "sale_test",
    golden_return => "return",
    golden_return_rounded => "return_rounded",
    golden_service_in => "service_in",
    golden_service_out => "service_out",
    golden_cash_advance => "cash_advance",
    golden_z_report => "z_report",
    golden_x_report => "x_report",
    golden_period_report => "period_report",
    golden_shift_open => "shift_open",
    golden_offline_begin => "offline_begin",
    golden_offline_end => "offline_end",
}

#[test]
fn every_line_is_exactly_the_configured_width_for_every_width() {
    // Property over the whole configured range: 18 ..= 160 characters, every fixture.
    for (name, profile, doc) in support::cases() {
        let items = layout(&doc, &profile, &LayoutOptions::default()).expect("layout");
        for chars in Width::MIN..=Width::MAX {
            let width = Width::new(chars).expect("in range");
            for line in render_text(&items, width) {
                assert_eq!(
                    line.chars().count(),
                    usize::from(chars),
                    "{name} at {chars}: {line:?}"
                );
            }
        }
    }
}

#[test]
fn no_text_is_lost_or_invented_by_wrapping() {
    // At every width the words of each text item come back in order (wrapping only moves
    // spaces), so nothing is cut off.
    for (name, profile, doc) in support::cases() {
        let items = layout(&doc, &profile, &LayoutOptions::default()).expect("layout");
        for chars in [18, 21, 29, 33, 40, 64] {
            let width = Width::new(chars).expect("in range");
            for item in &items {
                let PrintItem::Text { left, right, .. } = item else {
                    continue;
                };
                let want: String = [left.as_str(), right.as_deref().unwrap_or("")]
                    .concat()
                    .chars()
                    .filter(|c| *c != ' ')
                    .collect();
                let got: String = render_item(item, width)
                    .concat()
                    .chars()
                    .filter(|c| *c != ' ')
                    .collect();
                assert_eq!(got, want, "{name} at {chars}: {item:?}");
            }
        }
    }
}

#[test]
fn layout_and_render_are_deterministic() {
    for (name, profile, doc) in support::cases() {
        let a = layout(&doc, &profile, &LayoutOptions::default()).expect("layout");
        let b = layout(&doc.clone(), &profile.clone(), &LayoutOptions::default()).expect("layout");
        assert_eq!(a, b, "{name}: items differ between two runs");
        let ja = serde_json::to_string(&a).expect("json");
        let jb = serde_json::to_string(&b).expect("json");
        assert_eq!(ja, jb, "{name}: serialized items differ");
        for (_, width) in WIDTHS {
            assert_eq!(render_text(&a, width), render_text(&b, width), "{name}");
        }
    }
}

#[test]
fn the_diff_marks_changed_lines() {
    let d = line_diff("a\nb\nc\n", "a\nx\nc\n");
    assert_eq!(d, "--- golden\n+++ actual\n  a\n- b\n+ x\n  c\n");
}
