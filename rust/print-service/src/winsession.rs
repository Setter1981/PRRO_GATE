//! The Windows calls of a run in a person's session ([`crate::session`]): which session this
//! process is in, and leaving a console window that is only this program's. Compiled on Windows
//! only. Three calls of kernel32, all there since Windows XP.

use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;

/// The Windows session of this process.
pub(crate) fn id() -> Result<u32, String> {
    let mut session = 0u32;
    // SAFETY: `session` is a valid place for the answer; the number is this process's own.
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } == 0 {
        return Err(crate::winspool::last_error("ProcessIdToSessionId").to_string());
    }
    Ok(session)
}

/// Leave the console when no other process is in it: Windows then closes its window.
pub(crate) fn leave_own_console() {
    let mut processes = [0u32; 2];
    // SAFETY: `processes` has room for the two numbers its length says. The answer is how many
    // processes the console has (0: no console), however many of them were written.
    let count = unsafe { GetConsoleProcessList(processes.as_mut_ptr(), processes.len() as u32) };
    if count == 1 {
        // SAFETY: takes nothing and only detaches this process from its console.
        unsafe { FreeConsole() };
    }
}
