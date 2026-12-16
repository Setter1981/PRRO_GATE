//! The bridge as a Windows service — the parts that are plain code and tested anywhere: the
//! service's name and account, the command line it is registered with (and reading it back),
//! what `install` checks before it changes anything, and the folder rights it sets. What talks
//! to the service manager is in `windows::service`, compiled on Windows only.
//!
//! * The service `PrroTlsBridge` runs as its own virtual account `NT SERVICE\PrroTlsBridge` —
//!   no password, no rights of its own beyond what is granted here: read its keys folder,
//!   write its log folder, and (only with `--trust-file` / `--manage-hosts`) read and write
//!   exactly those two files. Its SID is fixed by the name ([`service_sid`]), so the rights can
//!   be set before the account has ever run.
//! * The keys folder: owner Administrators, no inheritance, full control for SYSTEM and
//!   Administrators, read for the service — ordinary users can neither list it nor read the
//!   private keys.
//! * Its `log` subfolder, the journal: written by the service, READ by every user of the PC
//!   (`BUILTIN\Users`: list and read, no write, no delete) — it holds transport facts only, and
//!   support must be able to read why the bridge refused something without Administrator
//!   rights. No right on the keys folder is needed for that: every account has "bypass
//!   traverse checking" (SeChangeNotifyPrivilege) by default, so the journal is reached by its
//!   full path through a folder the user cannot list.
//! * The command line: `"<exe>" service run --dir D --log L [--trust-file F] [--manage-hosts]`
//!   — everything the service needs is fixed there at install.

use std::path::{Path, PathBuf};

use crate::certs;
use crate::state::STATE_FOLDER;

/// The service's name.
pub const SERVICE_NAME: &str = "PrroTlsBridge";
/// The name shown in the list of services.
pub const DISPLAY_NAME: &str = "PRRO TLS bridge (test server only)";
/// The account it runs as: its own virtual account.
pub const ACCOUNT: &str = "NT SERVICE\\PrroTlsBridge";
/// The log's folder inside the data folder, when `--log` is not given.
pub const LOG_FOLDER: &str = "log";
pub const LOG_FILE: &str = "tls-bridge.log";
/// What the service manager is told a stop may take: the drain (5 s), closing what is left
/// (5 s), taking the two files back out, and a margin.
pub const STOP_WAIT_HINT_SECS: u64 = 30;

/// Well-known SIDs (language-independent, unlike the group names).
pub const SID_SYSTEM: &str = "S-1-5-18";
pub const SID_ADMINISTRATORS: &str = "S-1-5-32-544";
/// `BUILTIN\Users`: every user of the PC. Granted on the journal's folder only.
pub const SID_USERS: &str = "S-1-5-32-545";
/// What every user may do in the journal's folder and with what is created in it: read and
/// list (icacls `R` = FILE_GENERIC_READ) — no write, no delete, no execute.
pub const JOURNAL_READ: &str = "(OI)(CI)R";

pub fn description(log: &Path) -> String {
    format!(
        "Lets a cash-register program that speaks TLS 1.2 reach the tax service's TEST server \
         cabinet.tax.gov.ua:9443 (TLS 1.3 only); TLS 1.3 clients pass untouched. Loopback only. \
         Log: {}",
        log.display()
    )
}

/// SHA-1 (FIPS 180-4). Only for [`service_sid`]: Windows derives a service's SID from it.
pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut message = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bits.to_be_bytes());
    for chunk in message.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        for (state, add) in h.iter_mut().zip([a, b, c, d, e]) {
            *state = state.wrapping_add(add);
        }
    }
    let mut out = [0u8; 20];
    for (bytes, word) in out.chunks_exact_mut(4).zip(h) {
        bytes.copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// The SID of `NT SERVICE\<name>`: `S-1-5-80-` and the SHA-1 of the name in upper case,
/// UTF-16LE, as five little-endian numbers (what `sc showsid` prints).
pub fn service_sid(name: &str) -> String {
    let utf16: Vec<u8> = name
        .to_uppercase()
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let digest = sha1(&utf16);
    let parts: Vec<String> = digest
        .chunks_exact(4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]).to_string())
        .collect();
    format!("S-1-5-80-{}", parts.join("-"))
}

/// One argument as the C runtime (and Rust's `std::env::args` on Windows) splits it back.
pub fn quote(argument: &str) -> String {
    if !argument.is_empty() && !argument.contains([' ', '\t', '\n', '\x0b', '"']) {
        return argument.to_owned();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in argument.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(2 * backslashes + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(backslashes));
                backslashes = 0;
                out.push(c);
            }
        }
    }
    out.push_str(&"\\".repeat(2 * backslashes));
    out.push('"');
    out
}

/// The service's command line: the program in quotes, then the arguments.
pub fn command_line(exe: &str, arguments: &[String]) -> Result<String, String> {
    if exe.contains('"') {
        return Err(format!("the program's path holds a quote: {exe}"));
    }
    let mut line = format!("\"{exe}\"");
    for argument in arguments {
        line.push(' ');
        line.push_str(&quote(argument));
    }
    Ok(line)
}

/// A command line split as the C runtime does (`CommandLineToArgvW`'s rules): the program
/// (everything up to the next quote, or the first blank), then the arguments.
pub fn split_command_line(line: &str) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut at = 0;
    let mut out = Vec::new();
    // The program: no escapes.
    let mut program = String::new();
    if chars.first() == Some(&'"') {
        at = 1;
        while at < chars.len() && chars[at] != '"' {
            program.push(chars[at]);
            at += 1;
        }
        at += 1;
    } else {
        while at < chars.len() && !matches!(chars[at], ' ' | '\t') {
            program.push(chars[at]);
            at += 1;
        }
    }
    out.push(program);
    loop {
        while at < chars.len() && matches!(chars[at], ' ' | '\t') {
            at += 1;
        }
        if at >= chars.len() {
            return out;
        }
        let mut argument = String::new();
        let mut quoted = false;
        while at < chars.len() {
            match chars[at] {
                '\\' => {
                    let run = chars[at..].iter().take_while(|&&c| c == '\\').count();
                    at += run;
                    if chars.get(at) == Some(&'"') {
                        argument.push_str(&"\\".repeat(run / 2));
                        if run % 2 == 1 {
                            argument.push('"');
                            at += 1;
                        }
                    } else {
                        argument.push_str(&"\\".repeat(run));
                    }
                }
                '"' => {
                    if quoted && chars.get(at + 1) == Some(&'"') {
                        argument.push('"');
                        at += 2;
                    } else {
                        quoted = !quoted;
                        at += 1;
                    }
                }
                ' ' | '\t' if !quoted => break,
                c => {
                    argument.push(c);
                    at += 1;
                }
            }
        }
        out.push(argument);
    }
}

/// What the service is registered with: the folders, and the two foreign files it keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub dir: PathBuf,
    pub log: PathBuf,
    pub trust_file: Option<PathBuf>,
    pub manage_hosts: bool,
}

impl Layout {
    /// From the install's options, all made absolute (the service starts in System32). The log
    /// must be in a folder of its own inside the data folder: the service may write there, and
    /// must not be able to write its keys.
    pub fn new(
        dir: &Path,
        log: Option<&Path>,
        trust_file: Option<&Path>,
        manage_hosts: bool,
    ) -> Result<Self, String> {
        let absolute = |flag: &str, path: &Path| {
            std::path::absolute(path).map_err(|e| format!("{flag} {}: {e}", path.display()))
        };
        let dir = absolute("--dir", dir)?;
        let log = match log {
            Some(log) => absolute("--log", log)?,
            None => dir.join(LOG_FOLDER).join(LOG_FILE),
        };
        let log_folder = log.parent().unwrap_or(&log);
        if log_folder == dir || !log_folder.starts_with(&dir) {
            return Err(format!(
                "--log {}: must be in a folder of its own inside --dir (e.g. {}): the service \
                 may write there, and must not be able to write its keys",
                log.display(),
                dir.join(LOG_FOLDER).join(LOG_FILE).display()
            ));
        }
        let trust_file = trust_file
            .map(|f| absolute("--trust-file", f))
            .transpose()?;
        if let Some(file) = &trust_file {
            if file.starts_with(&dir) {
                return Err(format!(
                    "--trust-file {}: that is inside the bridge's own folder; it must be the \
                     other program's file",
                    file.display()
                ));
            }
        }
        Ok(Self {
            dir,
            log,
            trust_file,
            manage_hosts,
        })
    }

    pub fn log_folder(&self) -> PathBuf {
        self.log
            .parent()
            .map_or_else(|| self.dir.clone(), Path::to_path_buf)
    }

    /// `service run …` — the arguments the service manager starts the program with.
    pub fn arguments(&self) -> Result<Vec<String>, String> {
        let text = |path: &Path| {
            path.to_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("{} is not valid Unicode", path.display()))
        };
        let mut arguments = vec![
            "service".to_owned(),
            "run".to_owned(),
            "--dir".to_owned(),
            text(&self.dir)?,
            "--log".to_owned(),
            text(&self.log)?,
        ];
        if let Some(file) = &self.trust_file {
            arguments.push("--trust-file".to_owned());
            arguments.push(text(file)?);
        }
        if self.manage_hosts {
            arguments.push("--manage-hosts".to_owned());
        }
        Ok(arguments)
    }
}

/// What may already be in the data folder: the bridge's own files, its log folder, old logs.
/// Anything else is refused — install takes the folder's rights for the bridge alone.
pub fn foreign_entries(dir: &Path, log_folder: &Path) -> Result<Vec<String>, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let own = certs::files(dir);
    let mut foreign = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_own = own.contains(&path)
            || path == log_folder
            || path == dir.join(STATE_FOLDER)
            || (path.is_file() && name.to_ascii_lowercase().ends_with(".log"));
        if !is_own {
            foreign.push(name);
        }
    }
    foreign.sort();
    Ok(foreign)
}

/// `icacls` argument lists, in order, that close the data folder: owner Administrators; no
/// inheritance; full control for SYSTEM and Administrators, read for the service; what is
/// already inside back to inherited-only (`has_children`); the log folder writable by the
/// service and readable by every user (the journal) — the only grant to `BUILTIN\Users`; the
/// state folder (intent records, the record of the untouched copy) writable by the service and
/// closed like the keys.
pub fn folder_rights(
    dir: &Path,
    log_folder: &Path,
    sid: &str,
    has_children: bool,
) -> Vec<Vec<String>> {
    let dir = dir.display().to_string();
    let inside = format!("{dir}\\*");
    let state = format!("{dir}\\{STATE_FOLDER}");
    let mut commands = vec![
        vec![
            dir.clone(),
            "/setowner".into(),
            format!("*{SID_ADMINISTRATORS}"),
            "/C".into(),
            "/Q".into(),
        ],
        vec![
            dir,
            "/inheritance:r".into(),
            "/grant:r".into(),
            format!("*{SID_SYSTEM}:(OI)(CI)F"),
            format!("*{SID_ADMINISTRATORS}:(OI)(CI)F"),
            format!("*{sid}:(OI)(CI)RX"),
            "/C".into(),
            "/Q".into(),
        ],
    ];
    if has_children {
        commands.push(vec![
            inside.clone(),
            "/setowner".into(),
            format!("*{SID_ADMINISTRATORS}"),
            "/T".into(),
            "/C".into(),
            "/Q".into(),
        ]);
        commands.push(vec![
            inside,
            "/reset".into(),
            "/T".into(),
            "/C".into(),
            "/Q".into(),
        ]);
    }
    commands.push(vec![
        log_folder.display().to_string(),
        "/grant".into(),
        format!("*{sid}:(OI)(CI)M"),
        format!("*{SID_USERS}:{JOURNAL_READ}"),
        "/C".into(),
        "/Q".into(),
    ]);
    commands.push(vec![
        state,
        "/grant".into(),
        format!("*{sid}:(OI)(CI)M"),
        "/C".into(),
        "/Q".into(),
    ]);
    commands
}

/// The rights on each of the two foreign files, in icacls' specific-rights form: exactly
/// FILE_GENERIC_READ | FILE_GENERIC_WRITE — read and write the data, append, read and write
/// the attributes (the read-only mark) and extended attributes, read the security descriptor,
/// synchronize. No delete, no change of rights or owner, nothing on the folder.
pub const FILE_RIGHTS: &str = "(RD,WD,AD,REA,WEA,RA,WA,RC,S)";

/// `icacls` arguments that let the service read and write exactly `file` (no delete, no
/// rights on its folder).
pub fn file_grant(file: &Path, sid: &str) -> Vec<String> {
    vec![
        file.display().to_string(),
        "/grant".into(),
        format!("*{sid}:{FILE_RIGHTS}"),
        "/C".into(),
        "/Q".into(),
    ]
}

/// `icacls` arguments that take the service's rights on `file` away again.
pub fn file_revoke(file: &Path, sid: &str) -> Vec<String> {
    vec![
        file.display().to_string(),
        "/remove:g".into(),
        format!("*{sid}"),
        "/C".into(),
        "/Q".into(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn sha1_known_answers() {
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            hex(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex(&sha1(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        assert_eq!(
            hex(&sha1(&[b'a'; 1000])),
            "291e9a6c66994949b57ba5e650361e98fc36b1ba"
        );
    }

    #[test]
    fn the_service_sid_is_what_windows_derives() {
        // `sc showsid TrustedInstaller` on any Windows.
        assert_eq!(
            service_sid("TrustedInstaller"),
            "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464"
        );
        assert_eq!(
            service_sid(SERVICE_NAME),
            "S-1-5-80-2906379397-3100255646-3276714926-3769465980-1633174109"
        );
        assert_eq!(service_sid("prrotlsbridge"), service_sid(SERVICE_NAME));
    }

    #[test]
    fn arguments_are_quoted_so_that_they_split_back_the_same() {
        let cases = [
            "plain",
            "",
            "C:\\Program Files\\PrroTlsBridge\\x",
            "C:\\dir with space\\",
            "C:\\dir\\",
            "say \"hi\"",
            "back\\\\slashes \\\" mixed",
            "tab\there",
            "C:\\Users\\Мар'яна\\roots.pem",
        ];
        let arguments: Vec<String> = cases.iter().map(|c| (*c).to_owned()).collect();
        let line = command_line(
            "C:\\Program Files\\PrroTlsBridge\\tls-bridge.exe",
            &arguments,
        )
        .unwrap();
        let back = split_command_line(&line);
        assert_eq!(back[0], "C:\\Program Files\\PrroTlsBridge\\tls-bridge.exe");
        assert_eq!(&back[1..], &arguments[..], "{line}");
        assert_eq!(quote("C:\\dir with space\\"), "\"C:\\dir with space\\\\\"");
        assert_eq!(quote("plain"), "plain");
        assert!(command_line("a\"b", &[]).is_err());
    }

    /// An absolute root on this platform. (`/data` is NOT absolute on Windows: it is relative
    /// to the current drive, and `std::path::absolute` puts that drive in front.)
    fn absolute_root() -> PathBuf {
        PathBuf::from(if cfg!(windows) { "C:\\" } else { "/" })
    }

    fn text(path: &Path) -> String {
        path.to_str().unwrap().to_owned()
    }

    #[test]
    fn the_layout_keeps_the_log_apart_from_the_keys() {
        let root = absolute_root();
        let dir = root.join("data").join("PrroTlsBridge");
        let vendor = root.join("vendor").join("roots.pem");
        let layout = Layout::new(&dir, None, Some(&vendor), true).unwrap();
        // An absolute path comes back as it was given (no `\\?\` prefix on Windows).
        assert_eq!(layout.dir, dir);
        assert_eq!(layout.trust_file.as_deref(), Some(vendor.as_path()));
        assert_eq!(layout.log, dir.join("log").join("tls-bridge.log"));
        assert_eq!(layout.log_folder(), dir.join("log"));
        let arguments = layout.arguments().unwrap();
        let expected: Vec<String> = vec![
            "service".into(),
            "run".into(),
            "--dir".into(),
            text(&dir),
            "--log".into(),
            text(&dir.join("log").join("tls-bridge.log")),
            "--trust-file".into(),
            text(&vendor),
            "--manage-hosts".into(),
        ];
        assert_eq!(arguments, expected);
        assert!(
            arguments.iter().all(|a| !a.starts_with("\\\\?\\")),
            "{arguments:?}"
        );
        let plain = Layout::new(&dir, Some(&dir.join("logs").join("b.log")), None, false).unwrap();
        assert_eq!(plain.arguments().unwrap().len(), 6);
        for bad_log in [
            dir.join("b.log"),                    // beside the keys
            root.join("elsewhere").join("b.log"), // outside the folder
            root.join("data").join("b.log"),      // the folder's parent
        ] {
            let refusal = Layout::new(&dir, Some(&bad_log), None, false).unwrap_err();
            assert!(
                refusal.contains("a folder of its own inside --dir"),
                "{}: {refusal}",
                bad_log.display()
            );
        }
        let inside = Layout::new(&dir, None, Some(&dir.join("bridge-ca.pem")), false).unwrap_err();
        assert!(inside.contains("the other program's file"), "{inside}");
    }

    #[test]
    fn the_folder_rights_close_it_to_ordinary_users() {
        let sid = service_sid(SERVICE_NAME);
        let commands = folder_rights(
            Path::new("C:\\Data\\B"),
            Path::new("C:\\Data\\B\\log"),
            &sid,
            true,
        );
        let text: Vec<String> = commands.iter().map(|c| c.join(" ")).collect();
        assert_eq!(text[0], "C:\\Data\\B /setowner *S-1-5-32-544 /C /Q");
        assert_eq!(
            text[1],
            format!("C:\\Data\\B /inheritance:r /grant:r *S-1-5-18:(OI)(CI)F *S-1-5-32-544:(OI)(CI)F *{sid}:(OI)(CI)RX /C /Q")
        );
        assert_eq!(text[2], "C:\\Data\\B\\* /setowner *S-1-5-32-544 /T /C /Q");
        assert_eq!(text[3], "C:\\Data\\B\\* /reset /T /C /Q");
        assert_eq!(
            text[4],
            format!("C:\\Data\\B\\log /grant *{sid}:(OI)(CI)M *S-1-5-32-545:(OI)(CI)R /C /Q")
        );
        // The state folder: the service writes, ordinary users nothing (closed like the keys).
        assert_eq!(
            text[5],
            format!("C:\\Data\\B\\state /grant *{sid}:(OI)(CI)M /C /Q")
        );
        // Everyone (S-1-1-0) and Authenticated Users (S-1-5-11) nowhere.
        for line in &text {
            assert!(
                !line.contains("S-1-1-0") && !line.contains("S-1-5-11"),
                "{line}"
            );
        }
        assert_eq!(
            folder_rights(Path::new("C:\\D"), Path::new("C:\\D\\log"), &sid, false).len(),
            4
        );
        assert_eq!(
            file_grant(Path::new("C:\\V\\roots.pem"), &sid).join(" "),
            format!("C:\\V\\roots.pem /grant *{sid}:(RD,WD,AD,REA,WEA,RA,WA,RC,S) /C /Q")
        );
        assert_eq!(
            file_revoke(Path::new("C:\\V\\roots.pem"), &sid).join(" "),
            format!("C:\\V\\roots.pem /remove:g *{sid} /C /Q")
        );
    }

    /// The rule for ordinary users: the journal's folder readable (read and list only), the keys
    /// folder and everything else not at all — in both layouts (with and without older files
    /// inside, the default log folder and another one).
    #[test]
    fn every_user_may_read_the_journal_and_nothing_else() {
        let sid = service_sid(SERVICE_NAME);
        let users = format!("*{SID_USERS}:");
        for (log_folder, has_children) in [
            ("C:\\Data\\B\\log", true),
            ("C:\\Data\\B\\log", false),
            ("C:\\Data\\B\\journal", true),
        ] {
            let commands = folder_rights(
                Path::new("C:\\Data\\B"),
                Path::new(log_folder),
                &sid,
                has_children,
            );
            let mut journal_grants = Vec::new();
            for command in &commands {
                let target = command[0].as_str();
                let grants: Vec<&String> =
                    command.iter().filter(|a| a.starts_with(&users)).collect();
                if target == log_folder {
                    journal_grants.extend(grants);
                } else {
                    // The keys folder itself, and what is inside it (`\*`): never Users.
                    assert!(
                        grants.is_empty(),
                        "{log_folder}: Users granted on {target}: {command:?}"
                    );
                }
            }
            assert_eq!(
                journal_grants,
                [&format!("*{SID_USERS}:(OI)(CI)R")],
                "{log_folder}: the journal's folder must be readable by Users, read only"
            );
        }
        // Read only: no write, modify, full control or delete in it.
        assert_eq!(JOURNAL_READ, "(OI)(CI)R");
    }

    #[test]
    fn only_the_bridges_own_files_may_be_in_its_folder() {
        let dir = crate::tests::TempDir::new("svc-foreign");
        let log_folder = dir.path().join("log");
        assert_eq!(
            foreign_entries(&dir.path().join("absent"), &log_folder).unwrap(),
            Vec::<String>::new()
        );
        certs::init(dir.path()).unwrap();
        std::fs::create_dir_all(&log_folder).unwrap();
        std::fs::create_dir_all(dir.path().join("state")).unwrap();
        std::fs::write(dir.path().join("bridge.log"), b"old log").unwrap();
        assert_eq!(
            foreign_entries(dir.path(), &log_folder).unwrap(),
            Vec::<String>::new()
        );
        std::fs::write(dir.path().join("notes.txt"), b"x").unwrap();
        std::fs::create_dir_all(dir.path().join("Windows")).unwrap();
        assert_eq!(
            foreign_entries(dir.path(), &log_folder).unwrap(),
            ["Windows", "notes.txt"]
        );
    }
}
