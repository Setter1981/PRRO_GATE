//! A stand-in for the gateway program (`prro.exe`) in this package's own tests — never shipped
//! (windows/setup/build.sh puts only prro-webcheck-import.exe into the kit).
//!
//! It records what it was given — its arguments, its standard input, its environment — one line
//! per call in the file `STAND_IN_RECORD` names (each field hex-encoded), and answers like
//! `prro admin add-operator --outcome-codes`: a log-like line first, the token line, a line on
//! stderr that names the key file (the tool must never relay it), and the exit code. The answer
//! for a cashier comes from the file `STAND_IN_ANSWERS` names, lines `<tax number> <exit code>
//! <token> [field=value ...]` (`<token>` `NO_TOKEN`: an argument error without a token line, as an
//! older gateway gives); without a line: `0 REGISTERED valid_to=2049-12-31`.

use std::io::{Read, Write};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn main() {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let mut stdin = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut stdin);
    if let Some(record) = std::env::var_os("STAND_IN_RECORD") {
        let env: Vec<String> = std::env::vars_os()
            .map(|(k, v)| format!("{}={}", k.to_string_lossy(), v.to_string_lossy()))
            .collect();
        let line = format!(
            "args={} stdin={} env={}\n",
            hex(args.join("\u{1f}").as_bytes()),
            hex(&stdin),
            hex(env.join("\u{1f}").as_bytes())
        );
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(record)
            .expect("the record file");
        file.write_all(line.as_bytes()).expect("write the record");
    }
    let value_of = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
            .unwrap_or_default()
    };
    let inn = value_of("--inn");
    let answer = std::env::var_os("STAND_IN_ANSWERS")
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| {
            text.lines()
                .find_map(|l| l.strip_prefix(&format!("{inn} ")).map(str::to_string))
        })
        .unwrap_or_else(|| "0 REGISTERED valid_to=2049-12-31".to_string());
    let (code, token_line) = answer.split_once(' ').expect("<exit code> <token ...>");
    let code: i32 = code.parse().expect("an exit code");
    eprintln!("key opened from {}", value_of("--key-path"));
    if token_line == "NO_TOKEN" {
        eprintln!("error: unexpected argument '--outcome-codes' found");
        std::process::exit(code);
    }
    println!("2026-12-15T09:00:00Z  INFO prro: a log line before the answer");
    println!("ADD_OPERATOR_OUTCOME {token_line}");
    std::process::exit(code);
}
