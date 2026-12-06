//! `prro-webcheck-mirror translate …` — show what a recorded day would send to the gateway.
//! Nothing is sent anywhere by this command.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::process::ExitCode;

use prro_webcheck_mirror::spool;
use prro_webcheck_mirror::translate::{
    add_in_equivalent, translate, Config, Outcome, Session, Step,
};
use serde_json::{json, Value};

const USAGE: &str = "\
usage: prro-webcheck-mirror translate [options] <spool file>...

  Reads the tee's spool files (calls-YYYYMMDD.jsonl), in the order given, and prints what each
  recorded call would send to the gateway. Sends nothing.

options:
  --fn-map PROD=TEST    fiscal number in the spool -> TEST fiscal number of the gateway
                        (repeatable; a call for an unlisted number is never mirrored)
  --pay-map ID=TYPE     WebCheck payment form id -> CASH | CASHLESS_1 | CASHLESS_2 | CASHLESS_3
                        (repeatable; form 1 is CASH unless overridden)
  --summary             print only the counts - no receipt content, safe to share
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args, &mut std::io::stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(2)
        }
    }
}

fn run(args: &[String], out: &mut dyn Write) -> Result<(), String> {
    if args.first().map(String::as_str) != Some("translate") {
        return Err(USAGE.to_owned());
    }
    let mut config = Config::new();
    let mut summary_only = false;
    let mut files = Vec::new();
    let mut rest = args[1..].iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--summary" => summary_only = true,
            "--fn-map" | "--pay-map" => {
                let value = rest
                    .next()
                    .ok_or_else(|| format!("{arg} needs a value\n\n{USAGE}"))?;
                let (left, right) = value
                    .split_once('=')
                    .ok_or_else(|| format!("{arg} {value}: expected LEFT=RIGHT"))?;
                if arg == "--fn-map" {
                    config.fn_map.insert(left.to_owned(), right.to_owned());
                } else {
                    let id = left
                        .parse::<u32>()
                        .map_err(|_| format!("--pay-map {value}: the id must be a number"))?;
                    if !matches!(right, "CASH" | "CASHLESS_1" | "CASHLESS_2" | "CASHLESS_3") {
                        return Err(format!("--pay-map {value}: unknown payment type"));
                    }
                    config.pay_map.insert(id, right.to_owned());
                }
            }
            flag if flag.starts_with("--") => {
                return Err(format!("unknown option {flag}\n\n{USAGE}"))
            }
            file => files.push(file.to_owned()),
        }
    }
    if files.is_empty() {
        return Err(USAGE.to_owned());
    }

    let mut session = Session::default();
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut unreadable: u64 = 0;
    for file in &files {
        let reader = std::fs::File::open(file).map_err(|e| format!("{file}: {e}"))?;
        for (index, line) in std::io::BufReader::new(reader).lines().enumerate() {
            let line = line.map_err(|e| format!("{file}:{}: {e}", index + 1))?;
            if line.trim().is_empty() {
                continue;
            }
            let call = match spool::parse_line(&line) {
                Ok(call) => call,
                Err(spool::SpoolError::UnknownVersion(v)) => {
                    return Err(format!(
                        "{file}:{}: {}",
                        index + 1,
                        spool::SpoolError::UnknownVersion(v)
                    ));
                }
                Err(_) => {
                    // A torn line (the PC lost power mid-write) must not hide the rest of the day.
                    unreadable += 1;
                    continue;
                }
            };
            let outcome = translate(&call, &config, &mut session);
            let bucket = match &outcome {
                Outcome::Ignored => "ignored".to_owned(),
                Outcome::NotMirrored { code, .. } => format!("not_mirrored:{code}"),
                // A call that came through the add-in is counted as the WebCheck call it stands
                // for, marked so the two ways in can be told apart.
                Outcome::Mirror { .. } => match add_in_equivalent(&call) {
                    Some(equivalent) => format!("mirror:{} (add-in)", equivalent.verb),
                    None => format!("mirror:{}", call.verb),
                },
            };
            *counts.entry(bucket).or_default() += 1;
            if !summary_only && outcome != Outcome::Ignored {
                writeln!(out, "{}", render(&call, &outcome)).map_err(|e| e.to_string())?;
            }
        }
    }
    let summary = json!({"summary": counts, "unreadable_lines": unreadable});
    writeln!(out, "{summary}").map_err(|e| e.to_string())
}

fn render(call: &spool::SpoolCall, outcome: &Outcome) -> Value {
    let mut line = json!({"ts": call.ts, "pid": call.pid, "n": call.n, "verb": call.verb});
    match outcome {
        Outcome::Ignored => line["outcome"] = json!("ignored"),
        Outcome::NotMirrored { code, detail } => {
            line["outcome"] = json!("not_mirrored");
            line["code"] = json!(code);
            line["detail"] = json!(detail);
        }
        Outcome::Mirror { steps, notes } => {
            line["outcome"] = json!("mirror");
            line["notes"] = json!(notes);
            line["steps"] = steps
                .iter()
                .map(|step| match step {
                    Step::Post(command) => json!({"post": command}),
                    Step::ServiceOutAllCash {
                        fiscal_number,
                        cashier_id,
                        idempotency_key,
                    } => json!({
                        "service_out_all_cash": {
                            "fiscal_number": fiscal_number,
                            "cashier_id": cashier_id,
                            "idempotency_key": idempotency_key,
                        }
                    }),
                })
                .collect();
        }
    }
    line
}
