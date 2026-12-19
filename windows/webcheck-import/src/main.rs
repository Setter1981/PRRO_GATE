//! `prro-webcheck-import` — the cashiers of ONE WebCheck register onto a gateway register, with
//! the keys and key passwords WebCheck holds, through the gateway's `admin add-operator`.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use prro_webcheck_import::gateway::ProcessGateway;
use prro_webcheck_import::import::{run, Request};

const USAGE: &str = "\
usage: prro-webcheck-import --gateway <prro.exe> --config <prro.toml> --fn <gateway register>
                            --webcheck-dir <WebCheck folder> --webcheck-fn <register in WebCheck>
                            [--only-inn <tax number>]... [--dry-run]
       prro-webcheck-import --version

  Registers the cashiers of ONE WebCheck register on a gateway register, with the key files
  and key passwords WebCheck holds - nobody types them. Reads only the OPERATORS table of
  <WebCheck folder>\\DB\\<register in WebCheck>.db, opened read-only (never the folder's other
  files, never DB\\<register>_TS.db, the working data of a register in TEST mode). Each cashier
  goes to the gateway: `<prro.exe> admin add-operator --if-absent --outcome-codes ...`, his key
  password on its standard input; the gateway checks the key (there, opens, valid now, issued
  to him) and registers him exactly as add-operator does. A cashier already on the register
  with the same key is left as is; one that cannot be imported is skipped with the reason.
  Prints no password and no key path, tax numbers as their last 4 digits.

  --gateway       the gateway program (prro.exe)
  --config        the gateway's config, as add-operator takes it
  --fn            the gateway register (add-fn first). A production register takes the
                  cashiers of the same register in WebCheck only.
  --webcheck-dir  WebCheck's folder - the one that holds DB
  --webcheck-fn   the register's number in WebCheck
  --only-inn      only this cashier (tax number) of that register; repeatable. Without it: all.
  --dry-run       check everything, write nothing, print what would be done
  --version       which build this is (version+commit, `.dirty` if built from changed
                  sources, `+unknown` if built outside git) and the target it was built for

  Exit code: 0 - at least one cashier is (or, dry, would be) on the register; 65 - nobody
  could be imported; 64 / 65 / 66 - refused before anything was written; 69 - the gateway
  program could not be asked; 2 - the command line.
";

struct Options {
    gateway: PathBuf,
    config: OsString,
    request: Request,
}

fn parse(args: &[OsString]) -> Result<Options, String> {
    let mut gateway = None;
    let mut config = None;
    let mut fiscal_number = None;
    let mut webcheck_dir = None;
    let mut webcheck_fn = None;
    let mut only_inn = Vec::new();
    let mut dry_run = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let flag = arg.to_string_lossy();
        match flag.as_ref() {
            "--dry-run" => dry_run = true,
            "--help" | "-h" => return Err(String::new()),
            "--gateway" | "--config" | "--fn" | "--webcheck-dir" | "--webcheck-fn"
            | "--only-inn" => {
                let value = rest
                    .next()
                    .ok_or_else(|| format!("{flag} needs a value"))?
                    .clone();
                let text = || {
                    value
                        .clone()
                        .into_string()
                        .map_err(|_| format!("{flag}: not valid text"))
                };
                match flag.as_ref() {
                    "--gateway" => gateway = Some(PathBuf::from(value)),
                    "--config" => config = Some(value),
                    "--webcheck-dir" => webcheck_dir = Some(PathBuf::from(value)),
                    "--fn" => fiscal_number = Some(text()?),
                    "--webcheck-fn" => webcheck_fn = Some(text()?),
                    _ => only_inn.push(text()?),
                }
            }
            other => return Err(format!("unexpected argument {other}")),
        }
    }
    let need = |what: &str| format!("{what} is required");
    Ok(Options {
        gateway: gateway.ok_or_else(|| need("--gateway"))?,
        config: config.ok_or_else(|| need("--config"))?,
        request: Request {
            fiscal_number: fiscal_number.ok_or_else(|| need("--fn"))?,
            webcheck_dir: webcheck_dir.ok_or_else(|| need("--webcheck-dir"))?,
            webcheck_fn: webcheck_fn.ok_or_else(|| need("--webcheck-fn"))?,
            only_inn,
            dry_run,
        },
    })
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if args.len() == 1 && args[0] == "--version" {
        println!(
            "prro-webcheck-import {} ({})",
            prro_webcheck_import::BUILD_IDENTITY,
            prro_webcheck_import::BUILD_TARGET
        );
        return ExitCode::SUCCESS;
    }
    let options = match parse(&args) {
        Ok(options) => options,
        Err(message) if message.is_empty() => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("prro-webcheck-import: {message}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let mut gateway = ProcessGateway {
        program: options.gateway,
        config: options.config,
    };
    let code = run(
        &options.request,
        &mut gateway,
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
    );
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
