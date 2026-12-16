//! The command line: what each command takes, and the usage text.

use std::path::PathBuf;

pub const USAGE: &str = "\
usage: tls-bridge init --dir FOLDER
       tls-bridge run --dir FOLDER [--listen IP:PORT] [--listen-web IP:PORT] [--log FILE]
                      [--trust-file FILE] [--manage-hosts]
       tls-bridge trust-file add|remove --dir FOLDER --file FILE
       tls-bridge service install --dir FOLDER [--log FILE] [--trust-file FILE] [--manage-hosts]
       tls-bridge service uninstall
       tls-bridge service run --dir FOLDER --log FILE [--trust-file FILE] [--manage-hosts]

A STAND tool: lets a client program that speaks at most TLS 1.2 reach the tax service's TEST
server cabinet.tax.gov.ua:9443 (TLS 1.3 only). That name and port are fixed; nothing else is
served.

  init        Makes a local CA (valid for cabinet.tax.gov.ua only) and a server certificate
              for cabinet.tax.gov.ua, and writes them to FOLDER: bridge-ca.pem (the CA
              certificate, the only file the client program needs) and the keys. Refuses if any
              of its files is already there. Installs nothing into any certificate store.
  run         Listens on --listen (default 127.0.0.1:9443): a client that offers TLS 1.3 is
              passed through untouched; any other gets TLS 1.2 with the certificate from FOLDER,
              and the bridge talks TLS 1.3 to the test server, checking its certificate against
              this computer's trust store. Also on --listen-web (default 127.0.0.1:443): passed
              through only, for the web cabinet in a browser on this computer (if that port is
              taken, the bridge says so and goes on). cabinet.tax.gov.ua is resolved when a
              connection needs it, by DNS without the hosts file (Windows), kept 5 minutes; the
              bridge starts without a network. One line per connection - never a payload byte -
              goes to stderr and, with --log, is appended to FILE. Ctrl+C stops it: no new
              connections, open ones get 5 s to finish, then the rest are closed.
              --trust-file FILE  while running, the bridge's CA is in FILE (another program's
                                 PEM file of trusted roots): added at start (an untouched copy
                                 FILE.orig-DATE kept the first time), checked every 10 minutes,
                                 taken out at stop.
              --manage-hosts     (Windows) while running, the hosts file has the line
                                 '127.0.0.1 cabinet.tax.gov.ua # link-relay rehearsal' (the one
                                 relay-hosts.ps1 writes): added at start, taken out at stop.
  trust-file  The same add / remove of the CA, by hand (as at start / stop).
  service     Windows, from an administrator's prompt. install registers the service
              PrroTlsBridge (its own account NT SERVICE\\PrroTlsBridge, starts with Windows,
              restarted after a failure) with these settings, makes the keys with init if FOLDER
              has none, closes FOLDER to ordinary users (all but the log's folder, which any
              user may read), and starts it. Log default: FOLDER\\log\\tls-bridge.log.
              uninstall stops it, takes the two files back out and
              removes it; the keys and the log stay. run is what the service manager starts.

Exit 0 = done, 2 = refused (the reason is printed).
";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Options {
    pub dir: Option<PathBuf>,
    pub listen: Option<String>,
    pub listen_web: Option<String>,
    pub log: Option<PathBuf>,
    pub trust_file: Option<PathBuf>,
    pub file: Option<PathBuf>,
    pub manage_hosts: bool,
}

fn value_of<'a>(rest: &mut std::slice::Iter<'a, String>, flag: &str) -> Result<&'a String, String> {
    rest.next()
        .ok_or_else(|| format!("{flag} needs a value\n\n{USAGE}"))
}

/// The flags of one command: `allowed` besides `--dir`. A flag given twice is refused.
pub fn parse(args: &[String], allowed: &[&str]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut rest = args.iter();
    let mut seen: Vec<&str> = Vec::new();
    while let Some(arg) = rest.next() {
        let flag = arg.as_str();
        if flag != "--dir" && !allowed.contains(&flag) {
            return Err(format!("unexpected argument {flag}\n\n{USAGE}"));
        }
        if seen.contains(&flag) {
            return Err(format!("{flag} is given twice\n\n{USAGE}"));
        }
        seen.push(flag);
        let path = |rest: &mut std::slice::Iter<'_, String>| {
            value_of(rest, flag).map(|v| Some(PathBuf::from(v)))
        };
        match flag {
            "--dir" => options.dir = path(&mut rest)?,
            "--log" => options.log = path(&mut rest)?,
            "--trust-file" => options.trust_file = path(&mut rest)?,
            "--file" => options.file = path(&mut rest)?,
            "--listen" => options.listen = Some(value_of(&mut rest, flag)?.clone()),
            "--listen-web" => options.listen_web = Some(value_of(&mut rest, flag)?.clone()),
            "--manage-hosts" => options.manage_hosts = true,
            _ => return Err(format!("unexpected argument {flag}\n\n{USAGE}")),
        }
    }
    if options.dir.is_none() {
        return Err(format!("--dir FOLDER is required\n\n{USAGE}"));
    }
    if options.manage_hosts && !cfg!(windows) {
        return Err(
            "--manage-hosts: Windows only (the bridge resolves the name past the hosts file \
             there; elsewhere it would refuse its own line)"
                .to_owned(),
        );
    }
    Ok(options)
}

/// `run`'s flags.
pub const RUN: &[&str] = &[
    "--listen",
    "--listen-web",
    "--log",
    "--trust-file",
    "--manage-hosts",
];
/// `service run`'s flags (the listeners keep their defaults).
pub const SERVICE_RUN: &[&str] = &["--log", "--trust-file", "--manage-hosts"];
/// `service install`'s flags.
pub const SERVICE_INSTALL: &[&str] = &["--log", "--trust-file", "--manage-hosts"];
/// `trust-file add|remove`'s flags.
pub const TRUST_FILE: &[&str] = &["--file"];

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn each_command_takes_its_own_flags() {
        let options = parse(
            &args("--dir D --listen 127.0.0.1:1 --listen-web 127.0.0.1:2 --log L --trust-file T"),
            RUN,
        )
        .unwrap();
        assert_eq!(
            options,
            Options {
                dir: Some("D".into()),
                listen: Some("127.0.0.1:1".into()),
                listen_web: Some("127.0.0.1:2".into()),
                log: Some("L".into()),
                trust_file: Some("T".into()),
                file: None,
                manage_hosts: false,
            }
        );
        for (line, allowed, why) in [
            (
                "--dir D --listen 127.0.0.1:1",
                SERVICE_RUN,
                "unexpected argument --listen",
            ),
            ("--dir D --file F", RUN, "unexpected argument --file"),
            (
                "--dir D --trust-file T",
                TRUST_FILE,
                "unexpected argument --trust-file",
            ),
            (
                "--dir D --upstream prro.tax.gov.ua:443",
                RUN,
                "unexpected argument --upstream",
            ),
            ("--dir D --log", RUN, "--log needs a value"),
            ("--dir D --dir E", RUN, "--dir is given twice"),
            ("--log L", RUN, "--dir FOLDER is required"),
        ] {
            let refusal = parse(&args(line), allowed).unwrap_err();
            assert!(refusal.contains(why), "{line}: {refusal}");
        }
    }

    #[test]
    fn manage_hosts_is_windows_only() {
        let parsed = parse(&args("--dir D --manage-hosts"), RUN);
        if cfg!(windows) {
            assert!(parsed.unwrap().manage_hosts);
        } else {
            assert!(parsed.unwrap_err().contains("Windows only"));
        }
    }
}
