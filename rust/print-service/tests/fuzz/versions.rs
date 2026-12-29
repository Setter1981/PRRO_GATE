//! Lane V: a caller and a service of different versions. An answer of version 2 with anything new in
//! it is read by a caller of today, and what the service does not say it can do, it cannot; a
//! settings file with keys of another version starts, each of them named once. That version 1
//! answers and prints what it always did is `tests/v1_golden.rs`.

use print_contract::v2::{
    Ability, About, Align, Capabilities, Cutter, Double, DriverPage, ErrorAnswer, JobAnswer,
    LabelPrinterInfo, Outcome, PaperBase, Preview, PreviewKind, PreviewLine, PrinterList,
    PrinterStatus, QrDrawing, QueueSeen, Ready, SerialPortInfo, SerialPortList, SkippedItem, State,
    Status, StatusReason, StatusSource, Substituted, SystemPrinter, SystemPrinterList,
    UsbPrinterInfo, UsbPrinterList, WindowsQueue,
};
use print_service::config::Platform;
use print_service::Settings;
use proptest::collection::vec;
use proptest::option::of;
use proptest::prelude::*;
use proptest::sample::select;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

use crate::common::{check, ok, seeds, Verdict};
use crate::requests::{settings, survives};

/// What a service of tomorrow does to its answers: a bit of each number is used up at each place
/// where it could.
#[derive(Debug, Clone)]
struct Tomorrow {
    fields: u64,
    words: u64,
}

fn tomorrow() -> impl Strategy<Value = Tomorrow> {
    (any::<u64>(), any::<u64>()).prop_map(|(fields, words)| Tomorrow { fields, words })
}

fn take(bits: &mut u64) -> bool {
    let first = *bits & 1 == 1;
    *bits = bits.rotate_right(1);
    first
}

impl Tomorrow {
    /// Fields that are not known today, in the objects of `answer` at any depth.
    fn more_fields(&mut self, answer: &mut Value) {
        match answer {
            Value::Object(o) => {
                o.values_mut().for_each(|v| self.more_fields(v));
                if take(&mut self.fields) {
                    o.insert("zz_new".into(), json!({"kind": ["later", null, 1.5]}));
                }
                if take(&mut self.fields) {
                    o.insert("a_new".into(), json!("later"));
                }
            }
            Value::Array(a) => a.iter_mut().for_each(|v| self.more_fields(v)),
            _ => {}
        }
    }

    /// `word` in place of some of the words of a list that may grow.
    fn other_words(&mut self, answer: &mut Value, word: &str) {
        match answer {
            Value::Object(o) => {
                // A line of a preview; the `kind` of an item that was skipped is any word.
                let line = o.contains_key("align");
                for (key, value) in o.iter_mut() {
                    let grows = match key.as_str() {
                        "outcome" | "state" | "base" | "cut" | "qr" | "ready" | "source" | "queue" => {
                            true
                        }
                        "kind" | "double" => line,
                        _ => false,
                    };
                    if grows && value.is_string() && take(&mut self.words) {
                        *value = json!(word);
                    } else {
                        self.other_words(value, word);
                    }
                    if key == "reasons" {
                        let reasons = value.as_array_mut().unwrap().iter_mut();
                        let new = reasons.filter(|_| take(&mut self.words));
                        new.for_each(|r| *r = json!(word));
                    }
                }
            }
            Value::Array(a) => a.iter_mut().for_each(|v| self.other_words(v, word)),
            _ => {}
        }
    }
}

/// That a caller of today reads `answer` as it is, and as tomorrow's service gives it: the same but
/// for the words it does not know, which are `Unknown`.
fn reads<T>(answer: &T, tomorrow: &Tomorrow) -> Verdict
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    survives(answer)?;
    let as_read = |word: &str, fields: bool| -> Result<T, String> {
        let (mut t, mut json) = (tomorrow.clone(), serde_json::to_value(answer).unwrap());
        t.other_words(&mut json, word);
        if fields {
            t.more_fields(&mut json);
        }
        serde_json::from_value(json.clone()).map_err(|e| format!("{e}: {json}"))
    };
    let today = as_read("unknown", false)?;
    let new = as_read("zz_later", true)?;
    ok(new == today, || format!("{new:?} instead of {today:?}"))
}

fn words() -> impl Strategy<Value = String> {
    any::<String>()
}

fn some_words() -> impl Strategy<Value = Option<String>> {
    of(words())
}

fn job() -> impl Strategy<Value = JobAnswer> {
    let outcomes = [
        Outcome::Printed,
        Outcome::Queued,
        Outcome::AcceptedNotFinished,
        Outcome::Refused,
        Outcome::Failed,
        Outcome::NotReady,
    ];
    let said = (
        some_words(),
        some_words(),
        words(),
        of(any::<usize>()),
        some_words(),
    );
    let skipped = (0..9usize, words()).prop_map(|(index, kind)| SkippedItem { index, kind });
    let replaced =
        (1..99usize, words()).prop_map(|(count, characters)| Substituted { count, characters });
    let more = (
        vec(skipped, 0..3),
        any::<bool>(),
        of(any::<u32>()),
        some_words(),
        of(replaced),
        (of(any::<u8>()), any::<[bool; 7]>()),
        of(readiness()),
        seen_in_the_queue(),
    );
    (select(outcomes.to_vec()), said, more).prop_map(|(outcome, said, more)| JobAnswer {
        schema_version: 2,
        outcome,
        reason_code: said.0,
        reason_text: said.1,
        job_id: said.2,
        item_index: said.3,
        record_index: said.3,
        character: said.4,
        skipped: more.0,
        duplicate: more.1,
        pages: more.2,
        system_printer: more.3,
        substituted: more.4,
        texts_cut: said.3,
        qr_size_used: more.5 .0,
        qr_as_text: more.5 .1[0],
        barcode_as_text: more.5 .1[1],
        beep_unsupported: more.5 .1[2],
        job_id_reused: more.5 .1[3],
        text_scale_lowered: more.5 .1[4],
        image_skipped: more.5 .1[5],
        logo_skipped: more.5 .1[6],
        status: more.6,
        queue: more.7,
    })
}

fn seen_in_the_queue() -> impl Strategy<Value = Option<QueueSeen>> {
    of(select(vec![
        QueueSeen::Delivered,
        QueueSeen::Waiting,
        QueueSeen::Stuck,
        QueueSeen::Cancelled,
        QueueSeen::Deleted,
    ]))
}

fn readiness() -> impl Strategy<Value = Status> {
    let reasons = [
        StatusReason::PaperOut,
        StatusReason::PaperLow,
        StatusReason::CoverOpen,
        StatusReason::Offline,
        StatusReason::Error,
        StatusReason::CutterError,
        StatusReason::NoAnswer,
        StatusReason::NotConnected,
        StatusReason::QueuePaused,
        StatusReason::QueueOffline,
        StatusReason::QueuePaperOut,
        StatusReason::QueuePaperJam,
        StatusReason::QueueDoorOpen,
        StatusReason::QueueUserIntervention,
        StatusReason::QueueError,
    ];
    let sources = [
        StatusSource::PortSignal,
        StatusSource::UsbPortStatus,
        StatusSource::PrinterAnswer,
        StatusSource::WindowsQueue,
        StatusSource::None,
    ];
    let status = (
        select(vec![Ready::Yes, Ready::No, Ready::Unknown]),
        vec(select(reasons.to_vec()), 0..4),
        select(sources.to_vec()),
    );
    status.prop_map(|(ready, reasons, source)| Status {
        ready,
        reasons,
        source,
    })
}

/// A preview says of a job what the answer to it says, and the lines.
fn preview() -> impl Strategy<Value = Preview> {
    let kinds = [
        PreviewKind::Text,
        PreviewKind::Qr,
        PreviewKind::Barcode,
        PreviewKind::Image,
        PreviewKind::Logo,
    ];
    let doubles = [Double::Height, Double::Width, Double::Both];
    let line = (
        (select(kinds.to_vec()), words()),
        select(vec![Align::Left, Align::Center, Align::Right]),
        any::<[bool; 4]>(),
        (of(select(doubles.to_vec())), of(any::<[u8; 2]>())),
        (of(any::<u8>()), of(any::<u8>())),
    )
        .prop_map(|(what, align, flags, times, dots)| PreviewLine {
            kind: what.0,
            text: what.1,
            align,
            bold: flags[0],
            scale: times.1,
            underline: flags[2],
            inverse: flags[3],
            double: times.0,
            condensed: flags[1],
            size: dots.0,
            height: dots.1,
        });
    (any::<u16>(), vec(line, 0..4), job()).prop_map(|(chars_per_line, lines, job)| Preview {
        schema_version: 2,
        chars_per_line,
        lines,
        skipped: job.skipped,
        substituted: job.substituted,
        qr_size_used: job.qr_size_used,
        qr_as_text: job.qr_as_text,
        barcode_as_text: job.barcode_as_text,
        beep_unsupported: job.beep_unsupported,
        text_scale_lowered: job.text_scale_lowered,
        image_skipped: job.image_skipped,
        logo_skipped: job.logo_skipped,
    })
}

fn status() -> impl Strategy<Value = PrinterStatus> {
    let states = [
        State::Ready,
        State::NotReady,
        State::Unreachable,
        State::Unknown,
    ];
    let said = (
        words(),
        words(),
        select(states.to_vec()),
        some_words(),
        any::<usize>(),
    );
    let capabilities = (
        select(vec![PaperBase::Mm58, PaperBase::Mm80]),
        any::<u16>(),
        words(),
        any::<u8>(),
        select(vec![Cutter::None, Cutter::Partial, Cutter::Full]),
        select(vec![
            QrDrawing::Native,
            QrDrawing::Raster,
            QrDrawing::BitImage,
            QrDrawing::None,
        ]),
        (any::<bool>(), of(any::<u16>())),
    )
        .prop_map(
            |(base, chars_per_line, code_page, number, cut, qr, (drawer, area))| Capabilities {
                base,
                chars_per_line,
                code_page,
                code_page_number: number,
                cut,
                qr,
                drawer,
                print_area_dots: area,
            },
        );
    let page = (any::<[u32; 7]>(), 0..9999u32, words()).prop_map(|(n, mm10, font)| DriverPage {
        printable_width_px: n[0],
        printable_height_px: n[1],
        printable_width_mm: f64::from(mm10) / 10.0,
        dpi_x: n[2],
        dpi_y: n[3],
        cell_width_px: n[4],
        cell_height_px: n[5],
        font,
        font_height_px: n[6],
    });
    let more = (
        some_words(),
        some_words(),
        some_words(),
        of(page),
        some_words(),
        of(readiness()),
        of((vec(words(), 0..3), of(any::<u32>()))),
    );
    (said, capabilities, more).prop_map(|(said, capabilities, more)| PrinterStatus {
        schema_version: 2,
        name: said.0,
        method: said.1,
        state: said.2,
        state_text: said.3,
        status: more.5,
        queued: said.4,
        capabilities,
        last_error: more.0,
        last_error_at: more.1,
        last_printed_at: more.2,
        page: more.3,
        system_printer: more.4,
        windows_queue: more.6.map(|(flags, jobs)| WindowsQueue { flags, jobs }),
    })
}

const ABILITIES: &[&str] = &[
    "tcp",
    "serial",
    "file",
    "windows_raw",
    "unencodable",
    "usb",
    "raw",
    "later",
];

fn about() -> impl Strategy<Value = About> {
    let abilities = || vec(select(ABILITIES).prop_map(String::from), 0..4);
    (
        (words(), of(words()), words(), words(), of(words())),
        (vec(0..5u32, 0..3), any::<bool>(), abilities(), abilities()),
        (vec(words(), 0..3), of(any::<u32>()), 0..9usize),
    )
        .prop_map(|(said, can, more)| About {
            schema_version: 2,
            service_version: said.0,
            build: said.1,
            target: said.4,
            platform: said.2,
            schemas: can.0,
            described_printers: can.1,
            connections: can.2,
            features: can.3,
            ignored_settings: more.0,
            session: more.1,
            browser_origins: more.2,
            listen: said.3,
        })
}

type Lists = (
    SystemPrinterList,
    SerialPortList,
    UsbPrinterList,
    ErrorAnswer,
);

fn lists() -> impl Strategy<Value = Lists> {
    let printer =
        (words(), words(), words(), any::<bool>()).prop_map(|(name, driver, port, default)| {
            SystemPrinter {
                name,
                driver,
                port,
                default,
            }
        });
    let port = (words(), some_words(), any::<bool>()).prop_map(|(port, description, bluetooth)| {
        SerialPortInfo {
            port,
            description,
            bluetooth,
        }
    });
    let usb = (
        any::<[u16; 2]>(),
        [some_words(), some_words()],
        [some_words(), some_words()],
    );
    let usb = (usb, any::<bool>(), some_words()).prop_map(|(ids, can_open, why_not)| {
        let ([vendor_id, product_id], [serial, port_path], [manufacturer, model]) = ids;
        UsbPrinterInfo {
            vendor_id,
            product_id,
            serial,
            port_path,
            manufacturer,
            model,
            can_open,
            why_not,
        }
    });
    let error = (words(), words()).prop_map(|(reason_code, reason_text)| ErrorAnswer {
        schema_version: 2,
        reason_code,
        reason_text,
    });
    let lists = (vec(printer, 0..3), vec(port, 0..3), vec(usb, 0..3));
    (any::<bool>(), lists, error).prop_map(|(supported, (printers, ports, usb), error)| {
        let printers = SystemPrinterList {
            schema_version: 2,
            supported,
            printers,
        };
        let ports = SerialPortList {
            schema_version: 2,
            supported,
            ports,
        };
        let usb = UsbPrinterList {
            schema_version: 2,
            supported,
            printers: usb,
        };
        (printers, ports, usb, error)
    })
}

fn named() -> impl Strategy<Value = PrinterList> {
    let mm = || of((100..3000u32).prop_map(|n| f64::from(n) / 10.0));
    let label = (words(), words(), words(), mm(), mm()).prop_map(
        |(name, language, connection, width_mm, height_mm)| LabelPrinterInfo {
            name,
            language,
            connection,
            width_mm,
            height_mm,
        },
    );
    let lists = (vec(status(), 0..3), vec(label, 0..3), vec(words(), 0..3));
    lists.prop_map(|(printers, label_printers, fonts)| PrinterList {
        schema_version: 2,
        printers,
        label_printers,
        fonts,
    })
}

#[test]
fn an_answer_of_a_newer_service_is_read() {
    let answers = (job(), preview(), status(), about(), lists(), named());
    check(seeds!("answers"), (answers, tomorrow()), |(answers, t)| {
        let (job, preview, status, about, (printers, ports, usb, error), named) = answers;
        reads(named, t)?;
        reads(usb, t)?;
        reads(job, t)?;
        reads(preview, t)?;
        reads(status, t)?;
        reads(about, t)?;
        reads(printers, t)?;
        reads(ports, t)?;
        reads(error, t)
    });
}

#[test]
fn a_service_can_do_only_what_it_says() {
    #[rustfmt::skip]
    let fields = [
        "schemas", "described_printers", "connections", "features", "build", "session",
        "ignored_settings", "browser_origins", "listen", "target",
    ];
    #[rustfmt::skip]
    let must = ["schemas", "described_printers", "connections", "features", "listen"];
    let cases = (about(), of(select(fields.to_vec())), tomorrow());
    check(seeds!("about"), cases, |(about, left_out, t)| {
        let mut json = serde_json::to_value(about).unwrap();
        t.clone().more_fields(&mut json);
        if let Some(field) = left_out {
            json.as_object_mut().unwrap().remove(*field);
        }
        // What a caller cannot read, it does not use either.
        let read: Option<About> = serde_json::from_value(json.clone()).ok();
        let lacks = left_out.is_some_and(|f| must.contains(&f));
        ok(read.is_none() == lacks, || {
            format!("{read:?} out of {json}")
        })?;
        let can = |what| read.as_ref().is_some_and(|a| a.supports(what));
        let says = |field: &str, word: Value| {
            read.is_some() && json[field].as_array().is_some_and(|a| a.contains(&word))
        };
        for schema in 0..6u32 {
            let listed = says("schemas", json!(schema));
            ok(can(Ability::Schema(schema)) == listed, || {
                format!("schema {schema}: {json}")
            })?;
        }
        for &word in ABILITIES {
            let listed = says("connections", json!(word)) && json["described_printers"] == true;
            ok(can(Ability::Connection(word)) == listed, || {
                format!("connection {word}: {json}")
            })?;
            let listed = says("features", json!(word));
            ok(can(Ability::Feature(word)) == listed, || {
                format!("feature {word}: {json}")
            })?;
        }
        Ok(())
    });
}

#[test]
fn settings_of_another_version_start_and_name_what_they_passed_over() {
    let value = prop_oneof![
        Just(toml::Value::from(5)),
        Just(toml::Value::from("later")),
        Just(toml::Value::from(vec![true])),
        Just(toml::Value::Table(toml::toml! { queue_len = 7 })),
    ];
    // A table's number, a key and its value.
    let unknown = vec((0..5usize, "zz_[a-c]{1,2}", value), 0..6);
    let cases = (settings(), unknown);
    check(seeds!("unknown"), cases, |(file, unknown)| {
        let plain = Settings::from_toml_on(&file.text(), Platform::Windows);
        let mut file = file.clone();
        let mut names = Vec::new();
        for (table, key, value) in unknown {
            let (table, name) = match file.printers.get_mut(*table) {
                Some(p) => {
                    let shown = p["name"].as_str().unwrap();
                    let name = format!("printer #{} ({shown:?}): {key}", table + 1);
                    (p, name)
                }
                None => (&mut file.top, key.clone()),
            };
            table.insert(key.clone(), value.clone());
            names.push(name);
        }
        names.sort();
        names.dedup();
        let text = file.text();
        let read = Settings::from_toml_on(&text, Platform::Windows);
        let mut read = read.map_err(|e| format!("{e}:\n{text}"))?;
        let mut named = std::mem::take(&mut read.ignored);
        named.sort();
        ok(named == names, || format!("named {named:?}, not {names:?}"))?;
        ok(plain.is_ok_and(|p| p == read), || {
            format!("the known keys mean something else:\n{text}")
        })
    });
}
