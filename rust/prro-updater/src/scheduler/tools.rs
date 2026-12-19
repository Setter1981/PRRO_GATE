//! Windows' scheduler by Windows' own tools: `schtasks.exe` (create, run, query, read back,
//! delete) and `icacls.exe` (who may change the job's file). Proven by hand on Windows Vista
//! SP2 (32-bit), 2026-12-19: `schtasks /Create /TN <name> /XML <file> /F`, `/Run /TN`,
//! `/Query /TN <name> /XML`, `/Delete /TN <name> /F`, and plain `icacls <file>` on
//! `%SystemRoot%\System32\Tasks\<name>`. **`icacls <file> /save <file>` was not part of that
//! probe**: whether Vista's icacls saves the job file's ACL in the form read here is what
//! `prro-updater probe scheduler` finds out on the PC it runs on.
//!
//! The code is platform-neutral — only [`ToolScheduler::windows`] chooses Windows' tools — so
//! that every branch of it runs in the tests on any platform, with stand-in tools.
//!
//! Rules kept here:
//! - the tools are run by FULL path, `<SystemRoot>\System32\…` (`SystemRoot` from the
//!   environment, used only when it is an absolute drive path; else `C:\Windows`), never by a
//!   bare name — this program will run as the system account, where a search path is a hole.
//!   A 32-bit build on 64-bit Windows (`PROCESSOR_ARCHITEW6432` set) runs them from
//!   `<SystemRoot>\Sysnative`, the 64-bit ones: a 32-bit icacls would be redirected to
//!   `SysWOW64\Tasks`, where the job's file is not;
//! - no shell anywhere; output through pipes; every run has a deadline ([`DEADLINE`]), after
//!   which the tool is stopped;
//! - only exit codes, the XML read back and SDDL are decided on; a tool's own text (localized,
//!   in the console's code page) is kept, lossily decoded, for showing only.

use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::{
    check_name, parse_task_xml, sddl_protection, task_xml, JobFacts, JobSpec, Protection,
    Scheduler, SchedulerError,
};

/// How long one run of a tool may take.
pub const DEADLINE: Duration = Duration::from_secs(30);

/// How often a running tool is looked at.
const POLL: Duration = Duration::from_millis(20);

/// The most of a tool's output that is kept.
const MAX_OUTPUT: u64 = 1 << 20;

/// The most of its text a message shows.
const SHOWN_TEXT: usize = 200;

/// A tool: its program and the arguments that always come first (none for Windows' tools; a
/// test's stand-in is a shell with its script).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tool {
    pub program: PathBuf,
    pub leading: Vec<OsString>,
}

impl Tool {
    pub fn at(program: PathBuf) -> Tool {
        Tool {
            program,
            leading: Vec::new(),
        }
    }
}

/// What a tool left: its exit code (`None`: none, it was killed) and its output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl ToolOutput {
    /// Its text, for showing: both outputs, lossily decoded, on one line, shortened.
    pub fn shown(&self) -> String {
        let text = format!(
            "{} {}",
            decode_text(&self.stdout),
            decode_text(&self.stderr)
        );
        let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
        match one_line.char_indices().nth(SHOWN_TEXT) {
            Some((at, _)) => format!("{}…", &one_line[..at]),
            None => one_line,
        }
    }
}

/// Decode a tool's bytes: UTF-16 (little- or big-endian) after its byte-order mark, UTF-16LE
/// without one when the bytes look like it (an ASCII first character, then a zero), else UTF-8
/// with or without its mark — lossily: what is decided on is ASCII.
pub fn decode_text(bytes: &[u8]) -> String {
    fn utf16(bytes: &[u8], little: bool) -> String {
        let units = bytes.chunks(2).map(|pair| match (pair, little) {
            ([a, b], true) => u16::from_le_bytes([*a, *b]),
            ([a, b], false) => u16::from_be_bytes([*a, *b]),
            _ => 0xFFFD,
        });
        char::decode_utf16(units)
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect()
    }
    match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, true),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, false),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        [first, 0, ..] if *first != 0 && first.is_ascii() => utf16(bytes, true),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// A text as UTF-16LE after its byte-order mark: the scheduler's native form of a task file.
pub fn utf16le_with_bom(text: &str) -> Vec<u8> {
    let mut out = vec![0xFF, 0xFE];
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

/// Run a tool with `args`: its output through pipes, stdin closed, stopped at `deadline`.
pub fn run_tool(
    tool: &Tool,
    args: &[OsString],
    label: &str,
    deadline: Duration,
) -> Result<ToolOutput, SchedulerError> {
    let mut command = Command::new(&tool.program);
    command
        .args(&tool.leading)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: as the system account there is no console to show one in.
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn().map_err(|e| SchedulerError::NotStarted {
        tool: label.to_string(),
        why: e.to_string(),
    })?;
    let (sender, outputs) = mpsc::channel();
    for (index, pipe) in [
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .enumerate()
    {
        let sender = sender.clone();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(pipe) = pipe {
                let _ = pipe.take(MAX_OUTPUT).read_to_end(&mut bytes);
            }
            let _ = sender.send((index, bytes));
        });
    }
    drop(sender);
    let start = Instant::now();
    let timed_out = || SchedulerError::TimedOut {
        tool: label.to_string(),
        seconds: deadline.as_secs(),
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(timed_out());
            }
            Ok(None) => std::thread::sleep(POLL),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(SchedulerError::NotStarted {
                    tool: label.to_string(),
                    why: e.to_string(),
                });
            }
        }
    };
    let mut output = ToolOutput {
        code: status.code(),
        stdout: Vec::new(),
        stderr: Vec::new(),
    };
    for _ in 0..2 {
        let left = deadline.saturating_sub(start.elapsed());
        match outputs.recv_timeout(left) {
            Ok((0, bytes)) => output.stdout = bytes,
            Ok((_, bytes)) => output.stderr = bytes,
            Err(_) => return Err(timed_out()),
        }
    }
    Ok(output)
}

/// Is this an absolute Windows drive path (`X:\…` or `X:/…`), with no control character?
pub fn is_windows_drive_path(path: &OsStr) -> bool {
    let Some(path) = path.to_str() else {
        return false;
    };
    let b = path.as_bytes();
    b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b[2] == b'\\' || b[2] == b'/')
        && !path.chars().any(char::is_control)
}

/// `<base>\<name>`, with Windows' separator whatever platform builds it.
fn under(base: &OsStr, name: &str) -> PathBuf {
    let mut path = base.to_os_string();
    path.push("\\");
    path.push(name);
    PathBuf::from(path)
}

/// Windows' folders for the tools: where they are run from, and the scheduler's job files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsDirs {
    /// `<SystemRoot>\System32`, or `<SystemRoot>\Sysnative` for a 32-bit program on 64-bit
    /// Windows.
    pub tools: PathBuf,
    /// `<SystemRoot>\System32\Tasks` (as a native tool sees it).
    pub tasks: PathBuf,
}

/// The folders from the environment (`SystemRoot`, `PROCESSOR_ARCHITEW6432`).
pub fn windows_dirs(env: &dyn Fn(&str) -> Option<OsString>) -> WindowsDirs {
    let root = env("SystemRoot")
        .filter(|r| is_windows_drive_path(r))
        .unwrap_or_else(|| OsString::from(r"C:\Windows"));
    let root = root
        .to_str()
        .map(|r| OsString::from(r.trim_end_matches(['\\', '/'])))
        .unwrap_or(root);
    let system = if env("PROCESSOR_ARCHITEW6432").is_some() {
        "Sysnative"
    } else {
        "System32"
    };
    WindowsDirs {
        tools: under(&root, system),
        tasks: under(under(&root, "System32").as_os_str(), "Tasks"),
    }
}

/// The SDDL line of what `icacls <file> /save <out>` wrote for one file: UTF-16LE, the file's
/// name on one line, its SDDL on the next — that and nothing else.
pub fn icacls_saved_sddl(bytes: &[u8], file_name: &str) -> Result<String, String> {
    let text = decode_text(bytes);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    match lines[..] {
        [name, sddl] if name.eq_ignore_ascii_case(file_name) => Ok(sddl.to_string()),
        [name, _] => Err(format!("it names the file {name:?}, not {file_name:?}")),
        _ => Err(format!(
            "{} lines, not the file's name and its SDDL",
            lines.len()
        )),
    }
}

/// The scheduler driven by Windows' tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolScheduler {
    pub schtasks: Tool,
    pub icacls: Tool,
    /// The scheduler's folder of job files, as the icacls tool is given it.
    pub tasks_dir: PathBuf,
    /// Where this program's temporary files go (the probe gives `<state>/probe/`).
    pub work_dir: PathBuf,
    pub deadline: Duration,
}

fn arg(s: impl AsRef<OsStr>) -> OsString {
    s.as_ref().to_os_string()
}

impl ToolScheduler {
    /// Windows' own tools, from the environment's `SystemRoot`.
    pub fn windows(env: &dyn Fn(&str) -> Option<OsString>, work_dir: &Path) -> ToolScheduler {
        let dirs = windows_dirs(env);
        ToolScheduler {
            schtasks: Tool::at(under(dirs.tools.as_os_str(), "schtasks.exe")),
            icacls: Tool::at(under(dirs.tools.as_os_str(), "icacls.exe")),
            tasks_dir: dirs.tasks,
            work_dir: work_dir.to_path_buf(),
            deadline: DEADLINE,
        }
    }

    fn schtasks(&self, label: &str, args: &[OsString]) -> Result<ToolOutput, SchedulerError> {
        run_tool(&self.schtasks, args, label, self.deadline)
    }

    /// Run schtasks; exit 0 is done, anything else an error with its code.
    fn schtasks_done(&self, label: &str, args: &[OsString]) -> Result<ToolOutput, SchedulerError> {
        let output = self.schtasks(label, args)?;
        if output.code == Some(0) {
            Ok(output)
        } else {
            Err(SchedulerError::Exited {
                tool: label.to_string(),
                code: output.code,
                text: output.shown(),
            })
        }
    }

    /// A file of ours in the work folder: refused if something is already there by that name.
    fn fresh_path(&self, file: &str) -> Result<PathBuf, SchedulerError> {
        let path = self.work_dir.join(file);
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(path),
            Ok(_) => Err(SchedulerError::Local {
                what: path.display().to_string(),
                why: "is already there (not this run's; left as it is)".into(),
            }),
            Err(e) => Err(SchedulerError::Local {
                what: path.display().to_string(),
                why: e.to_string(),
            }),
        }
    }
}

fn checked(name: &str) -> Result<(), SchedulerError> {
    check_name(name).map_err(SchedulerError::Refused)
}

/// Remove a file of ours; one that is not there is fine.
fn remove(path: &Path) -> Result<(), SchedulerError> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(SchedulerError::Local {
            what: format!("removing {}", path.display()),
            why: e.to_string(),
        }),
        _ => Ok(()),
    }
}

impl Scheduler for ToolScheduler {
    /// The task definition into a NEW file of the work folder (UTF-16LE with its mark, the
    /// scheduler's native form, right for any path), `schtasks /Create /TN <name> /XML <file>
    /// /F`, the file removed whatever happened.
    fn create(&self, spec: &JobSpec) -> Result<(), SchedulerError> {
        let xml = task_xml(spec).map_err(SchedulerError::Refused)?;
        let file = self.fresh_path(&format!("{}.xml", spec.name))?;
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file)
            .and_then(|mut f| {
                f.write_all(&utf16le_with_bom(&xml))
                    .and_then(|()| f.sync_all())
            });
        let result = match written {
            Err(e) => Err(SchedulerError::Local {
                what: format!("writing {}", file.display()),
                why: e.to_string(),
            }),
            Ok(()) => self
                .schtasks_done(
                    "schtasks /Create",
                    &[
                        arg("/Create"),
                        arg("/TN"),
                        arg(&spec.name),
                        arg("/XML"),
                        arg(&file),
                        arg("/F"),
                    ],
                )
                .map(drop),
        };
        let removed = remove(&file);
        result.and(removed)
    }

    fn run_now(&self, name: &str) -> Result<(), SchedulerError> {
        checked(name)?;
        self.schtasks_done("schtasks /Run", &[arg("/Run"), arg("/TN"), arg(name)])
            .map(drop)
    }

    /// `schtasks /Query /TN <name> /XML`, the bytes decoded whatever the header says.
    fn read_back(&self, name: &str) -> Result<JobFacts, SchedulerError> {
        checked(name)?;
        let output = self.schtasks_done(
            "schtasks /Query /XML",
            &[arg("/Query"), arg("/TN"), arg(name), arg("/XML")],
        )?;
        parse_task_xml(&decode_text(&output.stdout)).map_err(|why| SchedulerError::Unreadable {
            what: "the job's definition".into(),
            why,
        })
    }

    /// `icacls <tasks>\<name> /save <a new file of the work folder>`, that file read (the
    /// file's name, then its SDDL) and removed. Anything else is "could not be read" — never
    /// "protected".
    fn protection(&self, name: &str) -> Result<Protection, SchedulerError> {
        checked(name)?;
        let saved = self.fresh_path(&format!("{name}.acl"))?;
        let job_file = under(self.tasks_dir.as_os_str(), name);
        let result = run_tool(
            &self.icacls,
            &[arg(&job_file), arg("/save"), arg(&saved)],
            "icacls /save",
            self.deadline,
        )
        .and_then(|output| match output.code {
            Some(0) => std::fs::read(&saved).map_err(|e| SchedulerError::Unreadable {
                what: "the job file's saved ACL".into(),
                why: e.to_string(),
            }),
            code => Err(SchedulerError::Exited {
                tool: "icacls /save".into(),
                code,
                text: output.shown(),
            }),
        })
        .and_then(|bytes| {
            icacls_saved_sddl(&bytes, name)
                .and_then(|sddl| sddl_protection(&sddl))
                .map_err(|why| SchedulerError::Unreadable {
                    what: "the job file's saved ACL".into(),
                    why,
                })
        });
        let removed = remove(&saved);
        match (result, removed) {
            (Ok(protection), Ok(())) => Ok(protection),
            (Err(e), _) | (Ok(_), Err(e)) => Err(e),
        }
    }

    fn delete(&self, name: &str) -> Result<(), SchedulerError> {
        checked(name)?;
        self.schtasks_done(
            "schtasks /Delete",
            &[arg("/Delete"), arg("/TN"), arg(name), arg("/F")],
        )
        .map(drop)
    }

    /// `schtasks /Query /TN <name>`: 0 there, 1 not there (schtasks' one failure code), any
    /// other an error.
    fn exists(&self, name: &str) -> Result<bool, SchedulerError> {
        checked(name)?;
        let output = self.schtasks("schtasks /Query", &[arg("/Query"), arg("/TN"), arg(name)])?;
        match output.code {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            code => Err(SchedulerError::Exited {
                tool: "schtasks /Query".into(),
                code,
                text: output.shown(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_bytes_decode_in_every_form_a_tool_writes() {
        assert_eq!(decode_text(b"plain"), "plain");
        assert_eq!(decode_text(b"\xEF\xBB\xBFbom"), "bom");
        assert_eq!(decode_text(&utf16le_with_bom("a\u{430}b")), "a\u{430}b");
        assert_eq!(decode_text(&[0xFE, 0xFF, 0, b'h', 0, b'i']), "hi");
        // UTF-16LE without its mark (icacls /save may write it so).
        assert_eq!(decode_text(&[b'o', 0, b'k', 0]), "ok");
        // ...only when the first byte is an ASCII character: two zeros, or a byte of the
        // console's code page before a zero, are not taken for UTF-16.
        assert_eq!(decode_text(&[0, 0, b'a']), "\0\0a");
        assert_eq!(decode_text(&[0x8e, 0]), "\u{fffd}\0");
        // The console's code page: not UTF-8 — lossy, the ASCII kept.
        assert_eq!(decode_text(b"<A>\x8e\xe8</A>"), "<A>\u{fffd}\u{fffd}</A>");
        // An odd byte at the end of UTF-16 is a replacement, not a panic.
        assert_eq!(decode_text(&[0xFF, 0xFE, b'x', 0, b'y']), "x\u{fffd}");
        assert_eq!(decode_text(&[]), "");
        assert_eq!(utf16le_with_bom("A"), vec![0xFF, 0xFE, b'A', 0]);
    }

    #[test]
    fn the_shown_text_is_one_shortened_line() {
        let output = ToolOutput {
            code: Some(1),
            stdout: b"ERROR:\r\n  denied ".to_vec(),
            stderr: b"\r\n more".to_vec(),
        };
        assert_eq!(output.shown(), "ERROR: denied more");
        let long = ToolOutput {
            code: Some(1),
            stdout: "x".repeat(500).into_bytes(),
            stderr: Vec::new(),
        };
        assert_eq!(long.shown(), format!("{}…", "x".repeat(200)));
    }

    #[test]
    fn the_tools_are_run_by_full_path_from_system_root() {
        let env = |name: &str| match name {
            "SystemRoot" => Some(OsString::from("D:\\WINNT\\")),
            _ => None,
        };
        let dirs = windows_dirs(&env);
        assert_eq!(dirs.tools, PathBuf::from("D:\\WINNT\\System32"));
        assert_eq!(dirs.tasks, PathBuf::from("D:\\WINNT\\System32\\Tasks"));
        let s = ToolScheduler::windows(&env, Path::new("/w"));
        assert_eq!(
            s.schtasks,
            Tool::at(PathBuf::from("D:\\WINNT\\System32\\schtasks.exe"))
        );
        assert_eq!(
            s.icacls,
            Tool::at(PathBuf::from("D:\\WINNT\\System32\\icacls.exe"))
        );
        assert_eq!(s.deadline, Duration::from_secs(30));
        assert_eq!(s.work_dir, PathBuf::from("/w"));
        // A SystemRoot that is not an absolute drive path is not used.
        for bad in [
            "Windows",
            "\\Windows",
            "C:Windows",
            "",
            "C:\\Win\ndows",
            "%SystemDrive%\\W",
        ] {
            let env = move |name: &str| (name == "SystemRoot").then(|| OsString::from(bad));
            assert_eq!(
                windows_dirs(&env).tools,
                PathBuf::from("C:\\Windows\\System32"),
                "{bad:?}"
            );
        }
        let none = |_: &str| -> Option<OsString> { None };
        assert_eq!(
            windows_dirs(&none),
            WindowsDirs {
                tools: PathBuf::from("C:\\Windows\\System32"),
                tasks: PathBuf::from("C:\\Windows\\System32\\Tasks"),
            }
        );
        // A 32-bit program on 64-bit Windows: the native tools, through Sysnative.
        let wow64 =
            |name: &str| (name == "PROCESSOR_ARCHITEW6432").then(|| OsString::from("AMD64"));
        assert_eq!(
            windows_dirs(&wow64),
            WindowsDirs {
                tools: PathBuf::from("C:\\Windows\\Sysnative"),
                tasks: PathBuf::from("C:\\Windows\\System32\\Tasks"),
            }
        );
        assert!(is_windows_drive_path(OsStr::new("c:/x")));
        assert!(is_windows_drive_path(OsStr::new("C:\\")));
        assert!(!is_windows_drive_path(OsStr::new("C:")));
        assert!(!is_windows_drive_path(OsStr::new("1:\\x")));
    }

    /// A file of ours that is not there is removed already; one that cannot be removed is an
    /// error (never "removed").
    #[test]
    fn removing_a_file_that_is_not_there_is_fine_and_a_failure_is_not() {
        let (_t, dir) = crate::record::tests::real_dir();
        assert_eq!(remove(&dir.join("absent")), Ok(()));
        let file = dir.join("present");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(remove(&file), Ok(()));
        assert!(!file.exists());
        // A folder is not removed as a file.
        assert!(matches!(remove(&dir), Err(SchedulerError::Local { .. })));
        assert!(dir.exists());
    }

    #[test]
    fn the_saved_acl_is_the_files_name_then_its_sddl() {
        let saved = utf16le_with_bom("PrroUpdaterProbe-1\r\nD:PAI(A;;FA;;;SY)(A;;FA;;;BA)\r\n");
        assert_eq!(
            icacls_saved_sddl(&saved, "prroupdaterprobe-1").unwrap(),
            "D:PAI(A;;FA;;;SY)(A;;FA;;;BA)"
        );
        // Without the mark too.
        let bare = &saved[2..];
        assert!(icacls_saved_sddl(bare, "PrroUpdaterProbe-1").is_ok());
        for (text, why) in [
            ("Other\r\nD:(A;;FA;;;SY)\r\n", "it names the file \"Other\""),
            ("PrroUpdaterProbe-1\r\n", "1 lines"),
            ("", "0 lines"),
            ("PrroUpdaterProbe-1\r\nD:\r\nmore\r\n", "3 lines"),
        ] {
            let got = icacls_saved_sddl(&utf16le_with_bom(text), "PrroUpdaterProbe-1").unwrap_err();
            assert!(got.starts_with(why), "{text:?}: {got}");
        }
    }

    #[cfg(unix)]
    mod with_stand_in_tools {
        //! The tool-driven scheduler against stand-ins: `/bin/sh` with a script that logs its
        //! arguments and answers as the test sets it up. Nothing of Windows is needed.

        use super::*;
        use crate::scheduler::tests::{spec, VISTA_READBACK};

        struct Stand {
            _dir: tempfile::TempDir,
            dir: PathBuf,
            work: PathBuf,
            scheduler: ToolScheduler,
        }

        /// A stand-in tool: `sh -c <script> <name> <args…>`.
        fn shell(script: &str) -> Tool {
            Tool {
                program: PathBuf::from("/bin/sh"),
                leading: vec![arg("-c"), arg(script), arg("tool")],
            }
        }

        impl Stand {
            fn new() -> Stand {
                let (dir_guard, dir) = crate::record::tests::real_dir();
                let work = dir.join("work");
                std::fs::create_dir(&work).unwrap();
                let d = dir.display();
                // schtasks: logs; /Create keeps the file it is given; /Query /XML answers with
                // answer.xml; /Query says "there" while the marker exists; `code` overrides.
                let schtasks = format!(
                    "printf '%s\\n' \"$*\" >> '{d}/schtasks.log'; \
                     [ -f '{d}/code' ] && exit $(cat '{d}/code'); \
                     case \"$1\" in \
                       /Create) cp \"$5\" '{d}/created.xml'; exit 0;; \
                       /Run) exit 0;; \
                       /Delete) rm -f '{d}/there'; exit 0;; \
                       /Query) if [ \"$4\" = /XML ]; then cat '{d}/answer.xml'; exit 0; fi; \
                               [ -f '{d}/there' ] && exit 0; exit 1;; \
                     esac; exit 9"
                );
                // icacls <file> /save <out>: writes saved.acl as <out>, or fails with `icode`.
                let icacls = format!(
                    "printf '%s\\n' \"$*\" >> '{d}/icacls.log'; \
                     [ -f '{d}/icode' ] && exit $(cat '{d}/icode'); \
                     [ -f '{d}/saved.acl' ] && cp '{d}/saved.acl' \"$3\"; exit 0"
                );
                let scheduler = ToolScheduler {
                    schtasks: shell(&schtasks),
                    icacls: shell(&icacls),
                    tasks_dir: PathBuf::from("C:\\Windows\\System32\\Tasks"),
                    work_dir: work.clone(),
                    deadline: Duration::from_secs(10),
                };
                Stand {
                    _dir: dir_guard,
                    dir,
                    work,
                    scheduler,
                }
            }

            fn log(&self, tool: &str) -> Vec<String> {
                std::fs::read_to_string(self.dir.join(format!("{tool}.log")))
                    .unwrap_or_default()
                    .lines()
                    .map(str::to_string)
                    .collect()
            }

            fn set(&self, file: &str, bytes: &[u8]) {
                std::fs::write(self.dir.join(file), bytes).unwrap();
            }

            fn work_files(&self) -> Vec<PathBuf> {
                std::fs::read_dir(&self.work)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .collect()
            }
        }

        /// A work folder that cannot be looked into (here: a file, not a folder) is an error
        /// naming the path — never taken for "nothing there" — and no tool is run.
        #[test]
        fn a_work_folder_that_cannot_be_looked_into_is_an_error() {
            let stand = Stand::new();
            let not_a_folder = stand.dir.join("not-a-folder");
            std::fs::write(&not_a_folder, b"x").unwrap();
            let scheduler = ToolScheduler {
                work_dir: not_a_folder.clone(),
                ..stand.scheduler.clone()
            };
            let job = spec();
            let path = not_a_folder.join(format!("{}.xml", job.name));
            match scheduler.fresh_path(&format!("{}.xml", job.name)) {
                Err(SchedulerError::Local { what, why }) => {
                    assert_eq!(what, path.display().to_string());
                    assert!(!why.contains("already there"), "{why}");
                }
                other => panic!("{other:?}"),
            }
            match scheduler.create(&job) {
                Err(SchedulerError::Local { what, .. }) => {
                    assert_eq!(what, path.display().to_string())
                }
                other => panic!("{other:?}"),
            }
            assert!(stand.log("schtasks").is_empty(), "no tool was run");
        }

        #[test]
        fn create_writes_the_definition_as_utf16_and_removes_its_file() {
            let stand = Stand::new();
            let job = spec();
            stand.scheduler.create(&job).unwrap();
            let file = stand.work.join(format!("{}.xml", job.name));
            assert_eq!(
                stand.log("schtasks"),
                vec![format!(
                    "/Create /TN {} /XML {} /F",
                    job.name,
                    file.display()
                )]
            );
            let created = std::fs::read(stand.dir.join("created.xml")).unwrap();
            assert_eq!(created, utf16le_with_bom(&task_xml(&job).unwrap()));
            assert!(
                stand.work_files().is_empty(),
                "the definition's file is removed"
            );
            // A refusal: the code kept, the file removed all the same.
            stand.set("code", b"1");
            let err = stand.scheduler.create(&job).unwrap_err();
            assert!(
                matches!(&err, SchedulerError::Exited { tool, code: Some(1), .. } if tool == "schtasks /Create"),
                "{err:?}"
            );
            assert!(stand.work_files().is_empty());
            // A file of that name already there: refused, and left as it is.
            std::fs::write(&file, b"someone's").unwrap();
            let err = stand.scheduler.create(&job).unwrap_err();
            assert!(matches!(err, SchedulerError::Local { .. }), "{err:?}");
            assert_eq!(std::fs::read(&file).unwrap(), b"someone's");
            // A job that cannot be written exactly: refused before anything is run.
            let mut bad = job.clone();
            bad.arguments.push("%X%".into());
            assert!(matches!(
                stand.scheduler.create(&bad),
                Err(SchedulerError::Refused(_))
            ));
            assert_eq!(stand.log("schtasks").len(), 2);
        }

        #[test]
        fn run_delete_and_exists_by_exit_codes() {
            let stand = Stand::new();
            let name = spec().name;
            stand.scheduler.run_now(&name).unwrap();
            assert!(!stand.scheduler.exists(&name).unwrap());
            stand.set("there", b"");
            assert!(stand.scheduler.exists(&name).unwrap());
            stand.scheduler.delete(&name).unwrap();
            assert!(!stand.scheduler.exists(&name).unwrap());
            assert_eq!(
                stand.log("schtasks"),
                vec![
                    format!("/Run /TN {name}"),
                    format!("/Query /TN {name}"),
                    format!("/Query /TN {name}"),
                    format!("/Delete /TN {name} /F"),
                    format!("/Query /TN {name}"),
                ]
            );
            // Any other code is an error carrying it; for /Run and /Delete anything but 0 is.
            stand.set("code", b"5");
            assert!(matches!(
                stand.scheduler.exists(&name),
                Err(SchedulerError::Exited { code: Some(5), .. })
            ));
            stand.set("code", b"1");
            assert!(matches!(
                stand.scheduler.run_now(&name),
                Err(SchedulerError::Exited { code: Some(1), .. })
            ));
            assert!(matches!(
                stand.scheduler.delete(&name),
                Err(SchedulerError::Exited { code: Some(1), .. })
            ));
            // A bad name is refused before any tool runs.
            let before = stand.log("schtasks").len();
            for call in [
                stand.scheduler.run_now("a b").map(drop),
                stand.scheduler.delete("/F").map(drop),
                stand.scheduler.exists("").map(drop),
                stand.scheduler.read_back("x\\y").map(drop),
                stand.scheduler.protection("..").map(drop),
            ] {
                assert!(matches!(call, Err(SchedulerError::Refused(_))), "{call:?}");
            }
            assert_eq!(stand.log("schtasks").len(), before);
        }

        #[test]
        fn read_back_decodes_whatever_the_header_says() {
            let stand = Stand::new();
            let name = spec().name;
            stand.set("answer.xml", VISTA_READBACK.as_bytes());
            let facts = stand.scheduler.read_back(&name).unwrap();
            assert_eq!(facts.user_id.as_deref(), Some("S-1-5-18"));
            assert_eq!(
                stand.log("schtasks"),
                vec![format!("/Query /TN {name} /XML")]
            );
            // In UTF-16 too.
            stand.set("answer.xml", &utf16le_with_bom(VISTA_READBACK));
            assert_eq!(stand.scheduler.read_back(&name).unwrap(), facts);
            // Not a task definition: could not be read.
            stand.set("answer.xml", b"ERROR: something");
            assert!(matches!(
                stand.scheduler.read_back(&name),
                Err(SchedulerError::Unreadable { .. })
            ));
            stand.set("code", b"1");
            assert!(matches!(
                stand.scheduler.read_back(&name),
                Err(SchedulerError::Exited { code: Some(1), .. })
            ));
        }

        #[test]
        fn protection_reads_the_saved_acl_and_removes_its_file() {
            let stand = Stand::new();
            let name = spec().name;
            let saved = stand.work.join(format!("{name}.acl"));
            stand.set(
                "saved.acl",
                &utf16le_with_bom(&format!(
                    "{name}\r\nD:PAI(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;BU)\r\n"
                )),
            );
            let p = stand.scheduler.protection(&name).unwrap();
            assert_eq!(
                p,
                Protection {
                    owner: None,
                    everybody: false,
                    others: vec![]
                }
            );
            assert_eq!(
                stand.log("icacls"),
                vec![format!(
                    "C:\\Windows\\System32\\Tasks\\{name} /save {}",
                    saved.display()
                )]
            );
            assert!(stand.work_files().is_empty(), "the saved ACL is removed");
            // A writer that is not the system or the administrators.
            stand.set(
                "saved.acl",
                &utf16le_with_bom(&format!("{name}\r\nD:(A;;FA;;;SY)(A;;FW;;;BU)\r\n")),
            );
            assert_eq!(
                stand.scheduler.protection(&name).unwrap().others,
                vec!["BU"]
            );
            // Not in the saved form, or not SDDL: could not be read — never protected.
            for text in [format!("{name}\r\n"), format!("{name}\r\nnot sddl\r\n")] {
                stand.set("saved.acl", &utf16le_with_bom(&text));
                assert!(matches!(
                    stand.scheduler.protection(&name),
                    Err(SchedulerError::Unreadable { .. })
                ));
                assert!(stand.work_files().is_empty());
            }
            // icacls fails: its code; nothing left behind.
            stand.set("icode", b"2");
            assert!(matches!(
                stand.scheduler.protection(&name),
                Err(SchedulerError::Exited { code: Some(2), .. })
            ));
            assert!(stand.work_files().is_empty());
            // icacls says done but wrote nothing: could not be read.
            std::fs::remove_file(stand.dir.join("icode")).unwrap();
            std::fs::remove_file(stand.dir.join("saved.acl")).unwrap();
            assert!(matches!(
                stand.scheduler.protection(&name),
                Err(SchedulerError::Unreadable { .. })
            ));
            // A file of that name already there: refused, left as it is, icacls not run.
            let runs = stand.log("icacls").len();
            std::fs::write(&saved, b"someone's").unwrap();
            assert!(matches!(
                stand.scheduler.protection(&name),
                Err(SchedulerError::Local { .. })
            ));
            assert_eq!(std::fs::read(&saved).unwrap(), b"someone's");
            assert_eq!(stand.log("icacls").len(), runs);
        }

        #[test]
        fn a_tool_that_does_not_finish_is_stopped_at_its_deadline() {
            let started = Instant::now();
            let err = run_tool(
                &shell("exec sleep 5"),
                &[],
                "slow",
                Duration::from_millis(300),
            )
            .unwrap_err();
            assert_eq!(
                err,
                SchedulerError::TimedOut {
                    tool: "slow".into(),
                    seconds: 0
                }
            );
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "{:?}",
                started.elapsed()
            );
        }

        #[test]
        fn a_tool_that_cannot_start_and_one_that_answers() {
            let err = run_tool(
                &Tool::at(PathBuf::from("/nonexistent/schtasks.exe")),
                &[],
                "schtasks /Query",
                DEADLINE,
            )
            .unwrap_err();
            assert!(
                matches!(&err, SchedulerError::NotStarted { tool, .. } if tool == "schtasks /Query"),
                "{err:?}"
            );
            let out = run_tool(
                &shell("printf out; printf err >&2; exit 3"),
                &[arg("ignored")],
                "t",
                DEADLINE,
            )
            .unwrap();
            assert_eq!(
                out,
                ToolOutput {
                    code: Some(3),
                    stdout: b"out".to_vec(),
                    stderr: b"err".to_vec()
                }
            );
            // The arguments reach the tool as they are: no shell in between.
            let out = run_tool(
                &shell("printf '%s|' \"$@\""),
                &[arg("a b"), arg("$HOME"), arg("\"q\"")],
                "t",
                DEADLINE,
            )
            .unwrap();
            assert_eq!(out.stdout, b"a b|$HOME|\"q\"|".to_vec());
        }
    }
}
