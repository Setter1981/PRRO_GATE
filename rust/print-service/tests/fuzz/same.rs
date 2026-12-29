//! Lane M: version 2 prints what version 1 prints. A job goes to a printer of the settings by its
//! name, then to the same printer described with the same profile.
//!
//! Two things differ by intention. Version 1 never tells a printer the width of its paper: the
//! described one is not told it either (`print_area_dots` 0). And `substitute`, only for a character
//! the code page lacks: such a job is sent with `refuse`, version 1's way. It is a rare one here: nearly every job is written in the
//! letters of the profile's own code page, so that there are papers to compare, not two refusals.

use print_contract::v2::{Profile, Unencodable};
use print_contract::Item;
use print_service::printers::Registry;
use print_service::{api, Settings};
use proptest::prelude::*;
use serde_json::{json, Value};

use crate::common::{check_met, ok, post_json, seeds, virtually, Tally};
use crate::fake::World;
use crate::jobs::{good_items, has, items, profile, Sheet};

/// The settings with the printer as `profile` has it, less what version 1 cannot say.
fn settings(profile: &Profile) -> Settings {
    let mut entry = String::from(
        "[[printer]]\nname = \"front\"\nmethod = \"escpos_tcp\"\naddress = \"192.0.2.10:9100\"\n",
    );
    for (key, value) in serde_json::to_value(profile).unwrap().as_object().unwrap() {
        // Words, numbers and flags are written in TOML as in JSON.
        entry += &format!("{key} = {value}\n");
    }
    Settings::from_toml(&entry).unwrap()
}

/// Whether the page has every character of the job's texts.
fn holds(items: &[Item], sheet: &Sheet) -> bool {
    items.iter().all(|item| {
        let text = match item {
            Item::Text { text, .. } => text.replace('\n', ""),
            Item::Pair { left, right, .. } => format!("{left}{right}"),
            Item::Rule { ch } => ch.clone(),
            _ => String::new(),
        };
        text.chars().all(|c| has(sheet.page, c))
    })
}

/// The job as this printer prints it: another letter of the page for each one it lacks, and no QR
/// code if it has none.
fn printable(items: Vec<Item>, sheet: &Sheet) -> Vec<Item> {
    let mut own = sheet.page.high_half().to_vec();
    own.retain(|c| has(sheet.page, *c));
    let letters = |text: String| -> String {
        let one = |c: char| match c {
            '\n' => c,
            c if has(sheet.page, c) => c,
            c => own[c as usize % own.len()],
        };
        text.chars().map(one).collect()
    };
    let printable = |item: Item| match item {
        Item::Text {
            text,
            align,
            bold,
            size,
        } => Item::Text {
            text: letters(text),
            align,
            bold,
            size,
        },
        Item::Pair { left, right, bold } => Item::Pair {
            left: letters(left),
            right: letters(right),
            bold,
        },
        Item::Rule { ch } => Item::Rule { ch: letters(ch) },
        Item::Qr { .. } if !sheet.has_qr => Item::Cut {},
        other => other,
    };
    items.into_iter().map(printable).collect()
}

/// Whether the job was printed, both times.
async fn both(items: &[Item], named: &Profile) -> Result<bool, String> {
    let world = World::new();
    let app = api::router(Registry::start_on(&settings(named), world.systems()));
    let mut described = named.clone();
    described.print_area_dots = Some(0);
    if !holds(items, &Sheet::from(named)) {
        described.unencodable = Some(Unencodable::Refuse);
    }
    let connection = json!({"kind": "tcp", "address": "192.0.2.10:9100"});
    let printer = json!({"connection": connection, "profile": described});
    let mut done: Vec<(u16, Value)> = Vec::new();
    for (path, schema, printer) in [("/v1/print", 1, json!("front")), ("/v2/print", 2, printer)] {
        let body = json!({"schema_version": schema, "printer": printer, "mode": "wait",
            "job_id": format!("order-{schema}"), "items": items});
        let (code, mut answer) = post_json(&app, path, &body).await;
        let fields = answer.as_object_mut().unwrap();
        fields.remove("schema_version");
        fields.remove("job_id");
        done.push((code, answer));
    }
    ok(done[0] == done[1], || {
        format!("two answers: {} and {}", done[0].1, done[1].1)
    })?;
    let jobs = world.attempts();
    let printed = done[0].0 == 200;
    ok(jobs.len() == if printed { 2 } else { 0 }, || {
        format!("{} jobs on the printer", jobs.len())
    })?;
    ok(!printed || jobs[0].bytes == jobs[1].bytes, || {
        format!(
            "two papers: {:02X?} and {:02X?}",
            jobs[0].bytes, jobs[1].bytes
        )
    })?;
    Ok(printed)
}

#[test]
fn a_described_printer_prints_what_the_named_one_does() {
    let named = || {
        profile().prop_map(|p| Profile {
            qr_size: None,
            feed_before: None,
            feed_after: None,
            cut_after: None,
            unencodable: None,
            ..p
        })
    };
    let jobs = prop_oneof![
        60 => (good_items(), named()).prop_map(|(items, named)| {
            (printable(items, &Sheet::from(&named)), named)
        }),
        1 => (items(), named()),
    ];
    let compared = Tally::of("two papers compared, not two refusals", 2);
    check_met(seeds!("same"), jobs, &[&compared], |(items, named)| {
        compared.when(virtually(both(items, named))?);
        Ok(())
    });
}
