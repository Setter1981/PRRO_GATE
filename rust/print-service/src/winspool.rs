//! The Windows print spooler (winspool): `unsafe` code behind the safe [`Spooler`] trait (with
//! `wingdi.rs`, which uses its helpers, the service's only `unsafe` code). Compiled on Windows
//! only.
//!
//! * Every opened printer is a [`PrinterHandle`], closed by `ClosePrinter` when it is dropped —
//!   on every path, errors included.
//! * A started document and page are [`Started`] guards, ended on every path in order (page,
//!   document, printer) — the order of Microsoft's own sample for sending RAW data to a printer.
//!   The success path ends them itself and checks the result: `EndDocPrinter` succeeding is what
//!   makes a job `printed`.
//! * Nothing is removed from a queue but one whole job of ours that its request wants deleted when it
//!   is stuck ([`delete_job`], the one `SetJob`): no `AbortPrinter`.
//! * Strings to Windows are built by one helper ([`wide`]: UTF-16, NUL-terminated, a NUL inside
//!   refused) and read by one ([`from_wide`]).
//! * The spooler's "Get…" / "Enum…" calls fill a buffer of `u64`s ([`filled`]), so the
//!   structures at its start are aligned; the strings they point to live in the same buffer and
//!   are copied out before it is dropped.
//! * The last-error value is read right after the call that failed, before anything else can
//!   call Windows (the guards' drops come later).

use std::ffi::c_void;
use std::mem::{align_of, size_of, size_of_val};
use std::ptr;

use print_contract::SystemPrinter;
use windows_sys::Win32::Foundation::{
    GetLastError, BOOL, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER,
    HANDLE,
};
use windows_sys::Win32::Graphics::Printing::{
    ClosePrinter, EndDocPrinter, EndPagePrinter, EnumPrintersW, GetDefaultPrinterW, GetJobW,
    GetPrinterW, OpenPrinterW, SetJobW, StartDocPrinterW, StartPagePrinter, WritePrinter,
    DOC_INFO_1W, JOB_CONTROL_DELETE, JOB_INFO_1W, PRINTER_ENUM_CONNECTIONS, PRINTER_ENUM_LOCAL,
    PRINTER_INFO_2W,
};

use crate::spooler::{flags, HandOverError, JobView, PrinterView, SpoolError, Spooler, Step};
use crate::windows_queue::QueueView;

/// The structures read out of a `u64` buffer need no stronger alignment.
const _: () = assert!(align_of::<PRINTER_INFO_2W>() <= align_of::<u64>());
const _: () = assert!(align_of::<JOB_INFO_1W>() <= align_of::<u64>());

/// The service's own numbers of the flags it reads (`spooler::flags`, used on every platform)
/// are the Windows SDK's.
macro_rules! same_as_windows {
    ($($name:ident),* $(,)?) => {
        const _: () = {
            $(assert!(flags::$name == windows_sys::Win32::Graphics::Printing::$name);)*
        };
    };
}

same_as_windows!(
    PRINTER_STATUS_PAUSED,
    PRINTER_STATUS_ERROR,
    PRINTER_STATUS_PENDING_DELETION,
    PRINTER_STATUS_PAPER_JAM,
    PRINTER_STATUS_PAPER_OUT,
    PRINTER_STATUS_MANUAL_FEED,
    PRINTER_STATUS_PAPER_PROBLEM,
    PRINTER_STATUS_OFFLINE,
    PRINTER_STATUS_IO_ACTIVE,
    PRINTER_STATUS_BUSY,
    PRINTER_STATUS_PRINTING,
    PRINTER_STATUS_OUTPUT_BIN_FULL,
    PRINTER_STATUS_NOT_AVAILABLE,
    PRINTER_STATUS_WAITING,
    PRINTER_STATUS_PROCESSING,
    PRINTER_STATUS_INITIALIZING,
    PRINTER_STATUS_WARMING_UP,
    PRINTER_STATUS_TONER_LOW,
    PRINTER_STATUS_NO_TONER,
    PRINTER_STATUS_PAGE_PUNT,
    PRINTER_STATUS_USER_INTERVENTION,
    PRINTER_STATUS_OUT_OF_MEMORY,
    PRINTER_STATUS_DOOR_OPEN,
    PRINTER_STATUS_SERVER_UNKNOWN,
    PRINTER_STATUS_POWER_SAVE,
    PRINTER_STATUS_SERVER_OFFLINE,
    PRINTER_STATUS_DRIVER_UPDATE_NEEDED,
    PRINTER_ATTRIBUTE_WORK_OFFLINE,
    JOB_STATUS_PAUSED,
    JOB_STATUS_ERROR,
    JOB_STATUS_DELETING,
    JOB_STATUS_SPOOLING,
    JOB_STATUS_PRINTING,
    JOB_STATUS_OFFLINE,
    JOB_STATUS_PAPEROUT,
    JOB_STATUS_PRINTED,
    JOB_STATUS_DELETED,
    JOB_STATUS_BLOCKED_DEVQ,
    JOB_STATUS_USER_INTERVENTION,
    JOB_STATUS_RESTART,
    JOB_STATUS_COMPLETE,
    JOB_STATUS_RETAINED,
    JOB_STATUS_RENDERING_LOCALLY,
);

/// The Windows print spooler.
pub(crate) struct WinSpool;

impl Spooler for WinSpool {
    fn print_raw(
        &self,
        printer: &str,
        document: &str,
        bytes: &[u8],
        go_on: &dyn Fn() -> bool,
    ) -> Result<u32, HandOverError> {
        print_raw(printer, document, bytes, go_on)
    }

    fn printer(&self, printer: &str) -> Result<PrinterView, SpoolError> {
        queue_view(printer).map(|view| view.printer)
    }

    fn queue(&self, printer: &str) -> Result<QueueView, SpoolError> {
        queue_view(printer)
    }

    fn delete(&self, printer: &str, job: u32) -> Result<(), SpoolError> {
        delete_job(printer, job)
    }

    fn job(&self, printer: &str, job: u32) -> Result<Option<JobView>, SpoolError> {
        job_view(printer, job)
    }

    fn printers(&self) -> Result<Vec<SystemPrinter>, SpoolError> {
        system_printers()
    }

    fn default_printer(&self) -> Result<Option<String>, SpoolError> {
        default_printer()
    }
}

/// A Windows error number as a [`SpoolError`] with the system's own text.
pub(crate) fn error(call: &'static str, code: u32) -> SpoolError {
    let text = std::io::Error::from_raw_os_error(code as i32).to_string();
    let suffix = format!(" (os error {code})");
    let text = text.strip_suffix(&suffix).unwrap_or(&text).trim();
    SpoolError::new(call, code, text)
}

/// The error of the Windows call that has just failed on this thread.
pub(crate) fn last_error(call: &'static str) -> SpoolError {
    // SAFETY: GetLastError only reads this thread's last-error value.
    error(call, unsafe { GetLastError() })
}

/// `s` as Windows wants a string: UTF-16, NUL-terminated. A NUL inside would cut the string
/// short on the Windows side, so it is refused.
pub(crate) fn wide(call: &'static str, s: &str) -> Result<Vec<u16>, SpoolError> {
    if s.contains('\0') {
        return Err(SpoolError::new(
            call,
            ERROR_INVALID_PARAMETER,
            format!("{s:?} has a NUL character"),
        ));
    }
    Ok(s.encode_utf16().chain(std::iter::once(0)).collect())
}

/// The string at `p`, up to its NUL; empty for a null pointer. Text that is not valid UTF-16 is
/// replaced, never refused.
///
/// # Safety
/// `p` is null or points to a NUL-terminated UTF-16 string that stays valid during the call.
pub(crate) unsafe fn from_wide(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    // SAFETY: by the caller's promise every unit up to and including the NUL is readable.
    while unsafe { *p.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: the `len` units before the NUL were just read.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
}

/// An open printer, closed when dropped.
pub(crate) struct PrinterHandle(pub(crate) HANDLE);

impl PrinterHandle {
    pub(crate) fn open(name: &str) -> Result<PrinterHandle, SpoolError> {
        let name = wide("OpenPrinterW", name)?;
        let mut handle: HANDLE = ptr::null_mut();
        // SAFETY: `name` is NUL-terminated and outlives the call; `handle` is a valid place for
        // the result; no defaults (null) asks for the caller's usual access, which is enough to
        // print and to read the printer and its jobs.
        let ok = unsafe { OpenPrinterW(name.as_ptr(), &mut handle, ptr::null()) };
        if ok == 0 {
            return Err(last_error("OpenPrinterW"));
        }
        if handle.is_null() {
            return Err(SpoolError::new(
                "OpenPrinterW",
                0,
                "it succeeded but gave no handle",
            ));
        }
        Ok(PrinterHandle(handle))
    }
}

impl Drop for PrinterHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful OpenPrinterW and is closed here only, once.
        unsafe { ClosePrinter(self.0) };
    }
}

#[derive(Clone, Copy)]
enum Part {
    Doc,
    Page,
}

/// A started document or page of an open printer: ended when dropped, unless
/// [`Started::end`] has ended it.
struct Started<'p> {
    printer: &'p PrinterHandle,
    part: Part,
    open: bool,
}

impl Started<'_> {
    fn end_now(&mut self) -> BOOL {
        self.open = false;
        // SAFETY: this part was started on this open handle and has not been ended yet (`open`
        // was true; it is false from here on, so it is ended once).
        unsafe {
            match self.part {
                Part::Doc => EndDocPrinter(self.printer.0),
                Part::Page => EndPagePrinter(self.printer.0),
            }
        }
    }

    /// End it now and say whether the spooler accepted the end.
    fn end(mut self) -> Result<(), SpoolError> {
        let call = match self.part {
            Part::Doc => "EndDocPrinter",
            Part::Page => "EndPagePrinter",
        };
        if self.end_now() == 0 {
            return Err(last_error(call));
        }
        Ok(())
    }
}

impl Drop for Started<'_> {
    fn drop(&mut self) {
        if self.open {
            self.end_now();
        }
    }
}

/// Start a `RAW` document named `document`; its guard and the queue's job number.
fn start_doc<'p>(
    printer: &'p PrinterHandle,
    document: &str,
) -> Result<(Started<'p>, u32), SpoolError> {
    let mut name = wide("StartDocPrinterW", document)?;
    let mut datatype = wide("StartDocPrinterW", "RAW")?;
    let info = DOC_INFO_1W {
        pDocName: name.as_mut_ptr(),
        pOutputFile: ptr::null_mut(),
        pDatatype: datatype.as_mut_ptr(),
    };
    // SAFETY: the handle is open; `info` is a DOC_INFO_1W (level 1) and the two strings it
    // points to outlive the call; no output file (null): the job goes to the printer's port.
    let job = unsafe { StartDocPrinterW(printer.0, 1, &info) };
    if job == 0 {
        return Err(last_error("StartDocPrinterW"));
    }
    let doc = Started {
        printer,
        part: Part::Doc,
        open: true,
    };
    Ok((doc, job))
}

/// Start a page of the document started on `printer`.
fn start_page(printer: &PrinterHandle) -> Result<Started<'_>, SpoolError> {
    // SAFETY: the handle is open and a document is started on it.
    if unsafe { StartPagePrinter(printer.0) } == 0 {
        return Err(last_error("StartPagePrinter"));
    }
    Ok(Started {
        printer,
        part: Part::Page,
        open: true,
    })
}

/// The largest piece one `WritePrinter` call is given.
const WRITE_PIECE: usize = 64 * 1024;

fn print_raw(
    printer: &str,
    document: &str,
    bytes: &[u8],
    go_on: &dyn Fn() -> bool,
) -> Result<u32, HandOverError> {
    let failed = |step: Step, error: SpoolError, written: usize| HandOverError::Failed {
        step,
        error,
        written,
    };
    let handle = PrinterHandle::open(printer).map_err(|e| failed(Step::Open, e, 0))?;
    if !go_on() {
        return Err(HandOverError::Abandoned);
    }
    let (doc, job) = start_doc(&handle, document).map_err(|e| failed(Step::StartDoc, e, 0))?;
    let page = start_page(&handle).map_err(|e| failed(Step::StartPage, e, 0))?;
    let mut written = 0usize;
    while written < bytes.len() {
        let piece = &bytes[written..bytes.len().min(written + WRITE_PIECE)];
        let mut took: u32 = 0;
        // SAFETY: the handle is open with a page started; `piece` is readable for its length,
        // which is at most 64 KiB and so fits a u32; `took` is a valid place for the count.
        let ok = unsafe {
            WritePrinter(
                handle.0,
                piece.as_ptr().cast::<c_void>(),
                piece.len() as u32,
                &mut took,
            )
        };
        if ok == 0 {
            return Err(failed(Step::Write, last_error("WritePrinter"), written));
        }
        if took == 0 {
            let none = SpoolError::new("WritePrinter", 0, "the queue took no bytes");
            return Err(failed(Step::Write, none, written));
        }
        written += (took as usize).min(piece.len());
    }
    page.end().map_err(|e| failed(Step::EndPage, e, written))?;
    doc.end().map_err(|e| failed(Step::EndDoc, e, written))?;
    Ok(job)
}

/// Call `call_with(buffer, size, &mut needed)` the way the spooler's Get / Enum functions want
/// it: first with no buffer to learn the size, then with a buffer of that size (again if the
/// answer grew in between). The buffer is `u64`s, so the structures the spooler writes at its
/// start are aligned.
pub(crate) fn filled(
    call: &'static str,
    mut call_with: impl FnMut(*mut u8, u32, &mut u32) -> BOOL,
) -> Result<Vec<u64>, SpoolError> {
    let mut buf: Vec<u64> = Vec::new();
    for _ in 0..4 {
        let size = u32::try_from(size_of_val(buf.as_slice()))
            .map_err(|_| SpoolError::new(call, 0, "the answer is too big"))?;
        let at = if buf.is_empty() {
            ptr::null_mut()
        } else {
            buf.as_mut_ptr().cast::<u8>()
        };
        let mut needed = 0u32;
        if call_with(at, size, &mut needed) != 0 {
            return Ok(buf);
        }
        // SAFETY: GetLastError only reads this thread's last-error value.
        let code = unsafe { GetLastError() };
        if code != ERROR_INSUFFICIENT_BUFFER || needed == 0 {
            return Err(error(call, code));
        }
        buf = vec![0u64; (needed as usize).div_ceil(size_of::<u64>())];
    }
    Err(SpoolError::new(
        call,
        ERROR_INSUFFICIENT_BUFFER,
        "the answer kept growing",
    ))
}

/// The structure the spooler wrote at the start of `buf`.
///
/// # Safety
/// The call that filled `buf` was asked for exactly a `T` (its level) and succeeded.
pub(crate) unsafe fn first<'b, T>(call: &'static str, buf: &'b [u64]) -> Result<&'b T, SpoolError> {
    if size_of_val(buf) < size_of::<T>() {
        return Err(SpoolError::new(
            call,
            0,
            "the answer is shorter than its structure",
        ));
    }
    // SAFETY: by the caller's promise the spooler wrote a `T` at the start of `buf`; the buffer
    // is long enough (just checked) and `u64`s are aligned for it (checked at compile time for
    // the structures read here).
    Ok(unsafe { &*buf.as_ptr().cast::<T>() })
}

fn queue_view(name: &str) -> Result<QueueView, SpoolError> {
    let handle = PrinterHandle::open(name)?;
    let buf = filled("GetPrinterW", |at, size, needed| {
        // SAFETY: the handle is open; `at` is null with size 0 or a buffer of `size` bytes
        // (`filled`); level 2 asks for a PRINTER_INFO_2W.
        unsafe { GetPrinterW(handle.0, 2, at, size, needed) }
    })?;
    // SAFETY: GetPrinterW level 2 filled `buf` with a PRINTER_INFO_2W.
    let info = unsafe { first::<PRINTER_INFO_2W>("GetPrinterW", &buf) }?;
    Ok(QueueView {
        printer: PrinterView {
            status: info.Status,
            attributes: info.Attributes,
        },
        jobs: Some(info.cJobs),
    })
}

/// Delete a job from the printer's queue. The spooler lets whoever printed a job do that.
fn delete_job(name: &str, job: u32) -> Result<(), SpoolError> {
    let handle = PrinterHandle::open(name)?;
    // SAFETY: the handle is open; level 0 with a null structure changes nothing of the job's
    // settings, only the command is carried out.
    if unsafe { SetJobW(handle.0, job, 0, ptr::null(), JOB_CONTROL_DELETE) } == 0 {
        return Err(last_error("SetJobW"));
    }
    Ok(())
}

fn job_view(name: &str, job: u32) -> Result<Option<JobView>, SpoolError> {
    let handle = PrinterHandle::open(name)?;
    let answer = filled("GetJobW", |at, size, needed| {
        // SAFETY: the handle is open; `at` is null with size 0 or a buffer of `size` bytes
        // (`filled`); level 1 asks for a JOB_INFO_1W.
        unsafe { GetJobW(handle.0, job, 1, at, size, needed) }
    });
    let buf = match answer {
        Ok(buf) => buf,
        // The spooler's answer for a job number its queue does not have (any more).
        Err(e) if e.code == ERROR_INVALID_PARAMETER => return Ok(None),
        Err(e) => return Err(e),
    };
    // SAFETY: GetJobW level 1 filled `buf` with a JOB_INFO_1W.
    let info = unsafe { first::<JOB_INFO_1W>("GetJobW", &buf) }?;
    // SAFETY: the job's strings are null or NUL-terminated strings inside `buf`, alive here.
    let (status_text, document) = unsafe { (from_wide(info.pStatus), from_wide(info.pDocument)) };
    Ok(Some(JobView {
        status: info.Status,
        status_text,
        document,
    }))
}

/// The default printer's name, now, for the user the service runs as; `None` when there is none
/// (`ERROR_FILE_NOT_FOUND` is how Windows says it).
fn default_printer() -> Result<Option<String>, SpoolError> {
    let mut buf: Vec<u16> = Vec::new();
    // Again when the name grew between the two calls (another printer became the default one).
    for _ in 0..4 {
        let mut len = buf.len() as u32;
        let at = if buf.is_empty() {
            ptr::null_mut()
        } else {
            buf.as_mut_ptr()
        };
        // SAFETY: `at` is null with length 0 (that asks for the length, in characters, the NUL
        // included) or a buffer with room for `len` characters.
        if unsafe { GetDefaultPrinterW(at, &mut len) } != 0 {
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let name = String::from_utf16_lossy(&buf[..end]);
            return Ok((!name.is_empty()).then_some(name));
        }
        // SAFETY: GetLastError only reads this thread's last-error value.
        match unsafe { GetLastError() } {
            ERROR_FILE_NOT_FOUND => return Ok(None),
            ERROR_INSUFFICIENT_BUFFER if len as usize > buf.len() => buf = vec![0; len as usize],
            code => return Err(error("GetDefaultPrinterW", code)),
        }
    }
    Err(SpoolError::new(
        "GetDefaultPrinterW",
        ERROR_INSUFFICIENT_BUFFER,
        "the name kept growing",
    ))
}

pub(crate) fn system_printers() -> Result<Vec<SystemPrinter>, SpoolError> {
    // Without an answer about the default printer the list is still the list: none is marked.
    let default = default_printer().ok().flatten().map(|d| d.to_lowercase());
    let mut returned = 0u32;
    let buf = filled("EnumPrintersW", |at, size, needed| {
        // SAFETY: no server name (null: this computer); level 2 asks for PRINTER_INFO_2W
        // entries; `at` / `size` per `filled`; `returned` is a valid place for the count.
        unsafe {
            EnumPrintersW(
                PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS,
                ptr::null(),
                2,
                at,
                size,
                needed,
                &mut returned,
            )
        }
    })?;
    let count = returned as usize;
    if count == 0 {
        return Ok(Vec::new());
    }
    if size_of_val(buf.as_slice()) < count * size_of::<PRINTER_INFO_2W>() {
        return Err(SpoolError::new(
            "EnumPrintersW",
            0,
            "the answer is shorter than its printers",
        ));
    }
    // SAFETY: EnumPrintersW level 2 wrote `count` PRINTER_INFO_2W at the start of `buf`; the
    // length is checked above and `u64`s are aligned for them.
    let infos =
        unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<PRINTER_INFO_2W>(), count) };
    let list = infos
        .iter()
        .map(|info| {
            // SAFETY: the printer's strings are null or NUL-terminated strings inside `buf`.
            let (name, driver, port) = unsafe {
                (
                    from_wide(info.pPrinterName),
                    from_wide(info.pDriverName),
                    from_wide(info.pPortName),
                )
            };
            let default = default.as_deref() == Some(name.to_lowercase().as_str());
            SystemPrinter {
                name,
                driver,
                port,
                default,
            }
        })
        .collect();
    Ok(list)
}

#[cfg(test)]
mod tests {
    //! The guards on a real print queue: the end of a part that the spooler refuses is an
    //! error, never taken for granted (`EndDocPrinter` succeeding is what makes a job printed).

    use super::*;

    /// The workflow's held test printer (`PRINT_SERVICE_TEST_HELD_PRINTER`): its queue only
    /// keeps jobs. Without it these tests fail on CI and are skipped elsewhere.
    fn held_printer() -> Option<String> {
        match std::env::var("PRINT_SERVICE_TEST_HELD_PRINTER") {
            Ok(name) if !name.trim().is_empty() => Some(name),
            _ if std::env::var_os("CI").is_some() => {
                panic!("PRINT_SERVICE_TEST_HELD_PRINTER must be set on CI (print-service.yml)")
            }
            _ => {
                eprintln!("skipped: no PRINT_SERVICE_TEST_HELD_PRINTER");
                None
            }
        }
    }

    #[test]
    fn the_end_of_a_document_the_spooler_refuses_is_an_error() {
        // A handle the spooler never gave (null): it refuses to end anything on it. (Ending a
        // document that was never started on a real handle it accepts — seen on the CI runner.)
        let refused = PrinterHandle(ptr::null_mut());
        for (part, call) in [(Part::Doc, "EndDocPrinter"), (Part::Page, "EndPagePrinter")] {
            let started = Started {
                printer: &refused,
                part,
                open: true,
            };
            let e = started.end().unwrap_err();
            assert_eq!(e.call, call, "{e}");
            assert_ne!(e.code, 0, "{e}");
        }
        // The same ends on a real printer, with a whole document: accepted.
        let Some(name) = held_printer() else { return };
        let handle = PrinterHandle::open(&name).expect("the held printer opens");
        let (doc, job) = start_doc(&handle, "ps-ci-guard").expect("a document started");
        assert!(job > 0);
        let page = start_page(&handle).expect("a page started");
        page.end().expect("the page ended");
        doc.end().expect("the document ended");
    }

    #[test]
    fn a_job_is_deleted_by_its_number_and_the_next_one_stays() {
        let Some(name) = held_printer() else { return };
        let print = |document| print_raw(&name, document, b"x", &|| true).expect("handed over");
        let (ours, other) = (print("ps-ci-deleted"), print("ps-ci-stays"));
        let jobs = || queue_view(&name).expect("the queue").jobs.expect("a count");
        assert!(jobs() >= 2, "both are held");
        delete_job(&name, ours).expect("deleted");
        // Gone at once, or marked so until the spooler has done it.
        let left = job_view(&name, ours).expect("the queue");
        let marked = flags::JOB_STATUS_DELETING | flags::JOB_STATUS_DELETED;
        assert!(left.is_none_or(|job| job.status & marked != 0));
        let stays = job_view(&name, other).expect("the queue");
        assert_eq!(stays.expect("still there").document, "ps-ci-stays");
        delete_job(&name, other).expect("deleted");
    }
}
