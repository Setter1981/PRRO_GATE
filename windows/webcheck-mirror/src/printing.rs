//! The paper of the answering entrance (`answer --print-url …`): the print block the gateway
//! gives with an issued document, handed to the print service (`docs/operations/print-service.md`)
//! as its contract wants it. What is printed, and what becomes of a failure, is
//! `answer_service`; here is only how.
//!
//! A failure is a reason code and nothing else: the print service's words may quote a receipt.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

use print_contract::{Align, Item, Mode, PrintRequest, PrinterRef, Size, SCHEMA_VERSION};
use serde::Deserialize;
use serde_json::Value;

/// `--print-timeout-ms`: how long the print service may take to answer.
pub const DEFAULT_TIMEOUT_MS: u64 = 3000;
/// The longest one. Never longer than what is left of the call's `--answer-budget-seconds`.
pub const MAX_TIMEOUT_MS: u64 = 10_000;

/// Reason codes of our own; the others are the gateway's `print_error` and the print service's
/// `reason_code`, as they came.
pub mod reason {
    /// The gateway's answer has no print block, and does not say why.
    pub const NO_PRINT_BLOCK: &str = "NO_PRINT_BLOCK";
    /// The block holds something this version does not know. Never printed without it.
    pub const UNKNOWN_PRINT_BLOCK: &str = "UNKNOWN_PRINT_BLOCK";
    /// No print service is known for the call's Windows session.
    pub const NO_PRINT_ADDRESS: &str = "NO_PRINT_ADDRESS";
    /// The print service cannot be reached: nothing was sent.
    pub const UNREACHABLE: &str = "PRINT_SERVICE_UNREACHABLE";
    /// It took the job and did not answer in time: it may still print it.
    pub const NO_ANSWER: &str = "PRINT_SERVICE_NO_ANSWER";
    /// Its answer is none of the contract's.
    pub const BAD_ANSWER: &str = "PRINT_SERVICE_BAD_ANSWER";
    /// The call's whole time (`--answer-budget-seconds`) had gone: nothing was sent.
    pub const NO_TIME_LEFT: &str = "NO_TIME_LEFT";
}

// ── the gateway's block → the contract's items ──────────────────────────────

/// `prro_print::PrintItem` (`rust/prro-print/src/text.rs`) as the gateway writes it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum GatewayItem {
    Text {
        left: String,
        /// With [`Placement::Split`] only.
        #[serde(default)]
        right: Option<String>,
        align: Placement,
        #[serde(default)]
        bold: bool,
        #[serde(default)]
        wide: bool,
    },
    Separator,
    Qr {
        content: String,
    },
    Feed {
        lines: u8,
    },
    Cut,
}

/// `prro_print::Align`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    Left,
    Center,
    Right,
    Split,
}

/// One item of the gateway's block as the print service takes it. A wide pair is printed in the
/// normal size: the contract's `pair` has none.
pub fn item(from: GatewayItem) -> Item {
    match from {
        GatewayItem::Text {
            left,
            right,
            align,
            bold,
            wide,
        } => {
            let align = match align {
                Placement::Split => {
                    return Item::Pair {
                        left,
                        right: right.unwrap_or_default(),
                        bold,
                    }
                }
                Placement::Left => Align::Left,
                Placement::Center => Align::Center,
                Placement::Right => Align::Right,
            };
            Item::Text {
                text: left,
                align,
                bold,
                size: if wide {
                    Size::DoubleWidth
                } else {
                    Size::Normal
                },
            }
        }
        GatewayItem::Separator => Item::Rule { ch: "-".to_owned() },
        GatewayItem::Qr { content } => Item::Qr {
            data: content,
            size: None,
        },
        GatewayItem::Feed { lines } => Item::Feed { lines },
        GatewayItem::Cut => Item::Cut {},
    }
}

/// What is to be printed, or the reason code why it cannot be.
pub type Paper = Result<Vec<Item>, String>;

/// The paper in a body of the gateway's: an answer asked with `?print=1`, or a reprint's.
pub fn paper(body: &Value) -> Paper {
    let block = &body["print"];
    if !block.is_object() {
        let code = body["print_error"].as_str().map(code);
        return Err(code.unwrap_or_else(|| reason::NO_PRINT_BLOCK.to_owned()));
    }
    Vec::<GatewayItem>::deserialize(&block["items"])
        .map(|items| items.into_iter().map(item).collect())
        .map_err(|_| reason::UNKNOWN_PRINT_BLOCK.to_owned())
}

/// Another program's code, held to the form of one: it is kept and shown.
fn code(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .take(64)
        .collect()
}

// ── the print service ───────────────────────────────────────────────────────

/// Where and what is printed, checked.
#[derive(Debug, Clone)]
pub struct Settings {
    /// `--print-url`: `http://127.0.0.1:PORT`.
    pub url: Option<String>,
    /// `--print-url-by-session`: the print service of Windows session N listens on this + N.
    pub session_base_port: Option<u16>,
    /// 1C's register → the printer's name; a register without one is not printed.
    pub printer_by_register: BTreeMap<String, String>,
    pub timeout: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            url: None,
            session_base_port: None,
            printer_by_register: BTreeMap::new(),
            timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
        }
    }
}

/// `--print-url`: plain HTTP to an address of this PC's loopback, as numbers. A receipt goes to
/// no other computer.
pub fn loopback_url(url: &str) -> Result<String, String> {
    url.strip_prefix("http://")
        .map(|rest| rest.strip_suffix('/').unwrap_or(rest))
        .and_then(|address| address.parse::<SocketAddr>().ok())
        .filter(|address| address.ip().is_loopback() && address.port() != 0)
        .map(|address| format!("http://{address}"))
        .ok_or_else(|| {
            format!("--print-url {url}: expected http://127.0.0.1:PORT, this PC's loopback")
        })
}

pub struct Printer {
    settings: Settings,
    agent: ureq::Agent,
}

impl Printer {
    /// `None`: printing is off, no address was given.
    pub fn new(settings: &Settings) -> Option<Self> {
        if settings.url.is_none() && settings.session_base_port.is_none() {
            return None;
        }
        Some(Self {
            settings: settings.clone(),
            agent: ureq::AgentBuilder::new()
                .timeout_connect(settings.timeout)
                .max_idle_connections(0)
                .redirects(0)
                .build(),
        })
    }

    /// The printer of 1C's register.
    pub fn name_of(&self, register: &str) -> Option<&str> {
        self.settings
            .printer_by_register
            .get(register)
            .map(String::as_str)
    }

    /// The print service of a call made in Windows session `ts_session`. A session's own service
    /// is never replaced by the common one: that would print at another till.
    fn address(&self, ts_session: Option<u32>) -> Option<String> {
        match (self.settings.session_base_port, ts_session) {
            (Some(base), Some(session)) => u32::from(base)
                .checked_add(session)
                .and_then(|port| u16::try_from(port).ok())
                .map(|port| format!("http://127.0.0.1:{port}")),
            _ => self.settings.url.clone(),
        }
    }

    /// Put a job in the printer's queue, within `left` and the timeout. `Err`: the reason code.
    /// The same `job_id` is printed once, however often it is handed off.
    pub fn hand_off(
        &self,
        printer: &str,
        ts_session: Option<u32>,
        job_id: &str,
        items: Vec<Item>,
        left: Duration,
    ) -> Result<(), String> {
        if left.is_zero() {
            return Err(reason::NO_TIME_LEFT.to_owned());
        }
        let address = self.address(ts_session).ok_or(reason::NO_PRINT_ADDRESS)?;
        let request = PrintRequest {
            schema_version: SCHEMA_VERSION,
            printer: PrinterRef::Name(printer.to_owned()),
            mode: Mode::Queue,
            wait_ms: None,
            job_id: Some(job_id.to_owned()),
            items,
        };
        let request = serde_json::to_string(&request).map_err(|e| e.to_string())?;
        let answered = self
            .agent
            .post(&format!("{address}/v1/print"))
            .timeout(self.settings.timeout.min(left))
            .set("Content-Type", "application/json")
            .send_string(&request);
        let response = match answered {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(ureq::Error::Transport(failed)) => {
                let code = match failed.kind() {
                    ureq::ErrorKind::ConnectionFailed => reason::UNREACHABLE,
                    _ => reason::NO_ANSWER,
                };
                return Err(code.to_owned());
            }
        };
        let text = response.into_string().map_err(|_| reason::NO_ANSWER)?;
        // Read by its two fields, not as the whole contract: a later version may add others.
        let answer: Value = serde_json::from_str(&text).unwrap_or_default();
        match answer["outcome"].as_str() {
            Some("queued" | "printed" | "accepted_not_finished") => Ok(()),
            Some("refused" | "failed") => Err(answer["reason_code"]
                .as_str()
                .map_or_else(|| reason::BAD_ANSWER.to_owned(), code)),
            _ => Err(reason::BAD_ANSWER.to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The gateway's JSON of one item, converted, as the print service's JSON.
    fn converted(from: Value) -> Value {
        let body = json!({"print": {"items": [from]}});
        serde_json::to_value(&paper(&body).unwrap()[0]).unwrap()
    }

    fn text(align: &str, right: Value, bold: bool, wide: bool) -> Value {
        json!({"t": "text", "left": "Хліб", "right": right, "align": align, "bold": bold, "wide": wide})
    }

    #[test]
    fn a_line_of_text_keeps_its_place_and_its_weight() {
        for align in ["left", "center", "right"] {
            for bold in [false, true] {
                assert_eq!(
                    converted(text(align, Value::Null, bold, false)),
                    json!({"kind": "text", "text": "Хліб", "align": align, "bold": bold, "size": "normal"})
                );
            }
        }
    }

    #[test]
    fn a_wide_line_is_double_width() {
        assert_eq!(
            converted(text("center", Value::Null, false, true))["size"],
            "double_width"
        );
    }

    #[test]
    fn a_split_line_is_a_pair() {
        assert_eq!(
            converted(text("split", json!("25,00"), true, false)),
            json!({"kind": "pair", "left": "Хліб", "right": "25,00", "bold": true})
        );
        assert_eq!(
            converted(text("split", Value::Null, false, false))["right"],
            ""
        );
    }

    #[test]
    fn a_separator_is_a_rule_of_dashes() {
        assert_eq!(
            converted(json!({"t": "separator"})),
            json!({"kind": "rule", "ch": "-"})
        );
    }

    #[test]
    fn a_qr_goes_without_a_size() {
        assert_eq!(
            converted(json!({"t": "qr", "content": "https://example.test/1"})),
            json!({"kind": "qr", "data": "https://example.test/1"})
        );
    }

    #[test]
    fn feed_and_cut_stay_what_they_are() {
        assert_eq!(
            converted(json!({"t": "feed", "lines": 3})),
            json!({"kind": "feed", "lines": 3})
        );
        assert_eq!(converted(json!({"t": "cut"})), json!({"kind": "cut"}));
    }

    #[test]
    fn no_block_is_its_reason_and_an_unknown_item_is_never_left_out() {
        let why = |body: Value| paper(&body).unwrap_err();
        assert_eq!(
            why(json!({"print": null, "print_error": "layout_failed"})),
            "layout_failed"
        );
        assert_eq!(why(json!({"ok": true})), reason::NO_PRINT_BLOCK);
        let unknown = json!({"print": {"items": [{"t": "cut"}, {"t": "logo"}]}});
        assert_eq!(why(unknown), reason::UNKNOWN_PRINT_BLOCK);
        assert_eq!(
            why(json!({"print": {"kind": "SALE"}})),
            reason::UNKNOWN_PRINT_BLOCK
        );
    }

    #[test]
    fn only_this_pcs_loopback_is_printed_to() {
        for ours in ["http://127.0.0.1:9120", "http://127.0.0.1:9120/"] {
            assert_eq!(loopback_url(ours).unwrap(), "http://127.0.0.1:9120");
        }
        for other in [
            "http://192.168.0.7:9120",
            "http://0.0.0.0:9120",
            "http://example.test:9120",
            "http://127.0.0.1:9120@example.test:80",
            "http://127.0.0.1",
            "http://127.0.0.1:0",
            "http://127.0.0.1:9120/v1/print",
            "https://127.0.0.1:9120",
            "127.0.0.1:9120",
        ] {
            assert!(loopback_url(other).is_err(), "{other}");
        }
    }

    #[test]
    fn a_session_has_its_own_print_service_or_the_common_one() {
        let address = |url: Option<&str>, base: Option<u16>, session: Option<u32>| {
            Printer::new(&Settings {
                url: url.map(str::to_owned),
                session_base_port: base,
                ..Settings::default()
            })
            .map(|printer| printer.address(session))
        };
        let common = Some("http://127.0.0.1:9120");
        let is = |port: u16| Some(Some(format!("http://127.0.0.1:{port}")));
        assert_eq!(address(None, None, Some(3)), None);
        assert_eq!(address(common, None, Some(3)), is(9120));
        assert_eq!(address(common, Some(9200), Some(3)), is(9203));
        assert_eq!(address(common, Some(9200), None), is(9120));
        assert_eq!(address(None, Some(9200), None), Some(None));
        // No such port: not the common one, which is another till's.
        for session in [336, u32::MAX] {
            assert_eq!(address(common, Some(65200), Some(session)), Some(None));
        }
        assert_eq!(address(common, Some(65200), Some(335)), is(65535));
    }
}
