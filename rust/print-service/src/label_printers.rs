//! The label printers the settings file names (`[[label_printer]]`): how to reach one, what it
//! understands, and the stock that is in it. A request that names one says of the stock only what is
//! other than that ([`add_the_stock`]).

use print_contract::v2::label::{LabelPrinter, LabelProfile, Stock};
use print_contract::v2::{reason, Connection, File, Serial, Tcp, Usb, WindowsRaw};
use print_contract::Method;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::config::{
    check_name, keys_of, method_available, unknown_keys, Platform, DEFAULT_PRINTER,
};
use crate::described::{check_label_printer, read_object, Host};
use crate::label;

/// One `[[label_printer]]` entry, checked.
#[derive(Debug, Clone, PartialEq)]
pub struct LabelPrinterSettings {
    pub name: String,
    pub printer: LabelPrinter,
    pub stock: Stock,
}

impl LabelPrinterSettings {
    /// As [`crate::config::Target::is_the_default_printer`].
    pub fn is_the_default(&self) -> bool {
        let to = &self.printer.connection;
        matches!(to, Connection::WindowsRaw(w) if w.printer == DEFAULT_PRINTER)
    }
}

/// The keys of an entry beside the stock's.
const OWN: [&str; 3] = ["name", "connection", "label_profile"];

/// The keys of `entry` that this version does not know, taken out of it: `colour`,
/// `connection.colour`. `Err`: as of [`unknown_keys`].
pub(crate) fn take_unknown(entry: &mut toml::Table) -> Result<Vec<String>, String> {
    let known: Vec<&str> = [&OWN, keys_of::<Stock>()].concat();
    let mut all = take(entry, &known)?;
    let of_a_part = |part: &mut toml::Table, name: &str, known: &[&str]| {
        let unknown = take(part, known).map_err(|e| format!("{name}.{e}"))?;
        let named = unknown.into_iter().map(|key| format!("{name}.{key}"));
        Ok::<Vec<String>, String>(named.collect())
    };
    if let Some(toml::Value::Table(connection)) = entry.get_mut("connection") {
        // A kind that is not there, or not for labels, is refused by the reading.
        let fields = match connection.get("kind").and_then(toml::Value::as_str) {
            Some("tcp") => keys_of::<Tcp>(),
            Some("windows_raw") => keys_of::<WindowsRaw>(),
            Some("serial") => keys_of::<Serial>(),
            Some("usb") => keys_of::<Usb>(),
            Some("file") => keys_of::<File>(),
            _ => &[],
        };
        if !fields.is_empty() {
            let known = [&["kind"], fields].concat();
            all.extend(of_a_part(connection, "connection", &known)?);
        }
    }
    if let Some(toml::Value::Table(profile)) = entry.get_mut("label_profile") {
        let known = keys_of::<LabelProfile>();
        all.extend(of_a_part(profile, "label_profile", known)?);
    }
    Ok(all)
}

fn take(table: &mut toml::Table, known: &[&str]) -> Result<Vec<String>, String> {
    let unknown = unknown_keys(table, known)?;
    for key in &unknown {
        table.remove(key);
    }
    Ok(unknown)
}

/// An entry without its unknown keys, checked as the request of a label is, and whether a build for
/// `platform` can reach such a printer.
pub(crate) fn read(
    mut entry: toml::Table,
    platform: Platform,
) -> Result<LabelPrinterSettings, String> {
    let name = match entry.remove("name") {
        Some(toml::Value::String(name)) => name,
        Some(_) => return Err("name must be a string".into()),
        None => return Err("name is missing".into()),
    };
    check_name(&name)?;
    let connection: Connection = part(&mut entry, "connection", Some("kind"))?;
    let label_profile: LabelProfile = part(&mut entry, "label_profile", None)?;
    let stock = toml::Value::Table(entry).try_into::<Stock>();
    let stock = stock.map_err(|e| e.to_string().trim().to_string())?;
    let printer = LabelPrinter {
        connection,
        label_profile,
    };
    let host = Host {
        platform,
        windows_service: false,
    };
    check_label_printer(&printer, host, "").map_err(|r| r.text)?;
    label::check_stock(&stock, &printer.label_profile)?;
    // Last, as of a receipt printer: the entry itself is right.
    if matches!(printer.connection, Connection::WindowsRaw(_)) {
        method_available(Method::WindowsRaw, platform)?;
    }
    Ok(LabelPrinterSettings {
        name,
        printer,
        stock,
    })
}

/// The table `key` of an entry.
fn part<T: DeserializeOwned>(
    entry: &mut toml::Table,
    key: &str,
    tag: Option<&str>,
) -> Result<T, String> {
    let part = entry.remove(key).ok_or(format!("{key} is missing"))?;
    if !part.is_table() {
        return Err(format!("{key} must be a table: {key} = {{…}}"));
    }
    let part = serde_json::to_value(part).map_err(|e| format!("{key}: {e}"))?;
    read_object(&part, key, tag, reason::BAD_PRINTER).map_err(|r| r.text)
}

/// Add to the `label` of a request what the settings say of the stock and it does not.
///
/// What belongs to a default that the request puts aside goes with it: the cutting, if the request
/// says another `after_print`; the gap, if it says another `media`.
pub(crate) fn add_the_stock(label: &mut Map<String, Value>, stock: &Stock) {
    let Ok(Value::Object(mut stock)) = serde_json::to_value(stock) else {
        return;
    };
    let gap = Value::from("gap");
    for (key, usual, with_it) in [
        ("after_print", &Value::Null, &["cut", "cut_every"][..]),
        ("media", &gap, &["gap_mm"]),
    ] {
        let default = stock.get(key).unwrap_or(usual);
        let said = label.get(key).filter(|said| !said.is_null());
        if said.is_some_and(|said| said != default) {
            for key in with_it {
                stock.remove(*key);
            }
        }
    }
    for (key, value) in stock {
        let said = label.entry(key).or_insert(Value::Null);
        if said.is_null() {
            *said = value;
        }
    }
}
