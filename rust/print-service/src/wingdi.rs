//! Windows GDI — the printer's driver draws the page: the service's second and last `unsafe`
//! module, behind the safe [`Drawer`] trait. Compiled on Windows only.
//!
//! * A device context is a [`Dc`] (deleted when dropped), a font a [`Gdi`] object (deleted when
//!   dropped), an object selected into a device context a [`Selected`] guard that puts the
//!   context's own object back when dropped — declared after what it selects, so it is dropped
//!   first: on every path, errors included, every object selected is put back, then deleted,
//!   then the context deleted, then the printer closed.
//! * A started document and page are [`Started`] guards, ended on every path (the page, then the
//!   document). `AbortDoc` is never called: it erases the job from the queue (see
//!   [`DrawError`]). The success path ends them itself and checks the result: `EndDoc`
//!   succeeding is what makes a job `printed`.
//! * Nothing that prompts is called: no print dialog, `DocumentPropertiesW` without a window and
//!   without `DM_IN_PROMPT`, and a printer whose port asks for a file name ([`prompting_port`])
//!   is refused before its device context is made. The system's default printer is never read
//!   or changed: the printer is always named.
//! * The DEVMODE (with the driver's own part after it) lives in a buffer of `u64`s, so the
//!   structure at its start is aligned.
//! * The plan is carried out by [`execute`] on any device context — the printer's, or (in this
//!   module's tests) a memory one holding a monochrome bitmap whose pixels are read back.

use std::mem::size_of;
use std::ptr;

use windows_sys::Win32::Graphics::Gdi::{
    CreateDCW, CreateFontW, DeleteDC, DeleteObject, ExtTextOutW, GetDeviceCaps, GetTextFaceW,
    PatBlt, SelectObject, SetBkMode, SetTextColor, BLACKNESS, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
    DEVMODEW, DM_IN_BUFFER, DM_OUT_BUFFER, DM_PAPERLENGTH, FF_MODERN, FIXED_PITCH, FW_BOLD,
    FW_NORMAL, GET_DEVICE_CAPS_INDEX, HDC, HGDIOBJ, HORZRES, LOGPIXELSX, LOGPIXELSY,
    NONANTIALIASED_QUALITY, OUT_TT_PRECIS, PHYSICALHEIGHT, TRANSPARENT, VERTRES,
};
use windows_sys::Win32::Graphics::Printing::{DocumentPropertiesW, GetPrinterW, PRINTER_INFO_2W};
use windows_sys::Win32::Storage::Xps::{EndDoc, EndPage, StartDocW, StartPage, DOCINFOW};

use crate::driver::{prompting_port, DrawError, DrawStep, Drawer, Measured, FACES};
use crate::plan::{font_box, Cmd, PageInfo, Plan};
use crate::spooler::SpoolError;
use crate::winspool::{filled, first, from_wide, last_error, wide, PrinterHandle};

/// Windows GDI.
pub(crate) struct WinGdi;

impl Drawer for WinGdi {
    fn measure(
        &self,
        printer: &str,
        wanted_length: Option<u32>,
        font: Option<&str>,
    ) -> Result<Measured, DrawError> {
        measure(printer, wanted_length, font, Port::Checked)
    }

    fn draw(
        &self,
        printer: &str,
        document: &str,
        wanted_length: Option<u32>,
        plan: &Plan,
        face: &str,
        go_on: &dyn Fn() -> bool,
    ) -> Result<u32, DrawError> {
        draw(
            printer,
            document,
            wanted_length,
            plan,
            face,
            go_on,
            Output::Port,
        )
    }
}

/// Whether a printer's port is checked for a file-name prompt.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Port {
    Checked,
    /// This module's tests only: a "print to a file" printer, given a file (no prompt then).
    #[cfg_attr(not(test), allow(dead_code))]
    NotChecked,
}

/// Where a document goes.
#[derive(Clone, Copy)]
enum Output<'a> {
    /// To the printer's port (the service: always).
    Port,
    /// Into this file — this module's tests only (a "print to a file" printer, no dialog);
    /// never a setting.
    #[cfg_attr(not(test), allow(dead_code))]
    File(&'a str),
}

fn failed(step: DrawStep) -> impl Fn(SpoolError) -> DrawError {
    move |error| DrawError::Failed { step, error }
}

/// A device context, deleted when dropped.
struct Dc(HDC);

impl Drop for Dc {
    fn drop(&mut self) {
        // SAFETY: the context came from a successful CreateDCW / CreateCompatibleDC and is
        // deleted here only, once; every object selected into it has been put back by then
        // (the `Selected` guards are dropped first).
        unsafe { DeleteDC(self.0) };
    }
}

/// A GDI object (a font; a bitmap in the tests), deleted when dropped.
struct Gdi(HGDIOBJ);

impl Drop for Gdi {
    fn drop(&mut self) {
        // SAFETY: the object came from a successful Create… call and is deleted here only,
        // once; it is no longer selected into a context (its `Selected` guard was dropped
        // first).
        unsafe { DeleteObject(self.0) };
    }
}

/// An object selected into a context: the context's own object is put back when dropped.
struct Selected {
    dc: HDC,
    old: HGDIOBJ,
}

impl Drop for Selected {
    fn drop(&mut self) {
        // SAFETY: `old` is the object `dc` had before; the context is alive (it is dropped
        // after this guard).
        unsafe { SelectObject(self.dc, self.old) };
    }
}

/// `SelectObject`'s answer for a failure (null, or `HGDI_ERROR` for a region).
fn select_failed(old: HGDIOBJ) -> bool {
    old.is_null() || old as isize == -1
}

/// Select `obj` into `dc`; the guard puts the context's own object back.
fn select(dc: HDC, obj: HGDIOBJ) -> Result<Selected, SpoolError> {
    // SAFETY: `dc` is a live context and `obj` a live object of a kind it takes.
    let old = unsafe { SelectObject(dc, obj) };
    if select_failed(old) {
        return Err(SpoolError::new(
            "SelectObject",
            0,
            "the object was not selected",
        ));
    }
    Ok(Selected { dc, old })
}

/// A part of the document, ended when dropped unless [`Started::end`] has ended it.
struct Started {
    dc: HDC,
    doc: bool,
    open: bool,
}

impl Started {
    fn end_now(&mut self) -> i32 {
        self.open = false;
        // SAFETY: this part was started on this live context and has not been ended yet
        // (`open` was true; it is false from here on, so it is ended once).
        unsafe {
            if self.doc {
                EndDoc(self.dc)
            } else {
                EndPage(self.dc)
            }
        }
    }

    /// End it now and say whether the driver accepted the end.
    fn end(mut self) -> Result<(), SpoolError> {
        let call = if self.doc { "EndDoc" } else { "EndPage" };
        if self.end_now() <= 0 {
            return Err(last_error(call));
        }
        Ok(())
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        if self.open {
            self.end_now();
        }
    }
}

/// The printer's port (`PRINTER_INFO_2W.pPortName`).
fn port_of(handle: &PrinterHandle) -> Result<String, SpoolError> {
    let buf = filled("GetPrinterW", |at, size, needed| {
        // SAFETY: the handle is open; `at` is null with size 0 or a buffer of `size` bytes
        // (`filled`); level 2 asks for a PRINTER_INFO_2W.
        unsafe { GetPrinterW(handle.0, 2, at, size, needed) }
    })?;
    // SAFETY: GetPrinterW level 2 filled `buf` with a PRINTER_INFO_2W.
    let info = unsafe { first::<PRINTER_INFO_2W>("GetPrinterW", &buf) }?;
    // SAFETY: the port name is null or a NUL-terminated string inside `buf`, alive here.
    Ok(unsafe { from_wide(info.pPortName) })
}

/// The driver's settings for a new document (its DEVMODE and the driver's own part after it).
struct DevMode(Vec<u64>);

impl DevMode {
    fn ptr(&mut self) -> *mut DEVMODEW {
        self.0.as_mut_ptr().cast()
    }
}

/// The DEVMODE for a document on the printer `name`: the driver's own, or with the paper
/// `wanted_length` tenths of a millimetre long (the width as the driver has it) and merged by the
/// driver, which keeps what it cannot do as it was.
fn devmode(
    handle: &PrinterHandle,
    name: &[u16],
    wanted_length: Option<u32>,
) -> Result<DevMode, SpoolError> {
    // SAFETY: a size query (no buffers, mode 0); `name` is NUL-terminated; no window, so
    // nothing can prompt.
    let size = unsafe {
        DocumentPropertiesW(
            ptr::null_mut(),
            handle.0,
            name.as_ptr(),
            ptr::null_mut(),
            ptr::null(),
            0,
        )
    };
    if size <= 0 {
        return Err(last_error("DocumentPropertiesW"));
    }
    let bytes = (size as usize).max(size_of::<DEVMODEW>());
    let mut dm = DevMode(vec![0u64; bytes.div_ceil(size_of::<u64>())]);
    let p = dm.ptr();
    // SAFETY: `p` has room for `size` bytes (what the driver just asked for) and is aligned for
    // a DEVMODEW; DM_OUT_BUFFER writes the driver's settings there; no window, no prompt.
    let r = unsafe {
        DocumentPropertiesW(
            ptr::null_mut(),
            handle.0,
            name.as_ptr(),
            p,
            ptr::null(),
            DM_OUT_BUFFER,
        )
    };
    if r < 0 {
        return Err(last_error("DocumentPropertiesW"));
    }
    if let Some(tenths) = wanted_length {
        // SAFETY: `p` points to the DEVMODEW the driver just wrote; the fields set are plain
        // integers of its fixed part (the buffer is at least a whole DEVMODEW).
        unsafe {
            (*p).dmFields |= DM_PAPERLENGTH;
            (*p).Anonymous1.Anonymous1.dmPaperLength = tenths.min(i16::MAX as u32) as i16;
        }
        // SAFETY: input and output are this one buffer, as in Microsoft's own example of
        // changing a printer's settings; DM_IN_BUFFER | DM_OUT_BUFFER has the driver merge the
        // change and write the result back; no window, no DM_IN_PROMPT: nothing prompts.
        let r = unsafe {
            DocumentPropertiesW(
                ptr::null_mut(),
                handle.0,
                name.as_ptr(),
                p,
                p,
                DM_IN_BUFFER | DM_OUT_BUFFER,
            )
        };
        if r < 0 {
            return Err(last_error("DocumentPropertiesW"));
        }
    }
    Ok(dm)
}

/// The printer's device context, with the DEVMODE `dm`.
fn printer_dc(name: &[u16], dm: &mut DevMode) -> Result<Dc, SpoolError> {
    let driver = wide("CreateDCW", "WINSPOOL")?;
    // SAFETY: the two strings are NUL-terminated and outlive the call; `dm` is the driver's
    // own DEVMODE as DocumentPropertiesW wrote it.
    let dc = unsafe { CreateDCW(driver.as_ptr(), name.as_ptr(), ptr::null(), dm.ptr()) };
    if dc.is_null() {
        return Err(last_error("CreateDCW"));
    }
    Ok(Dc(dc))
}

fn device_cap(dc: &Dc, what: GET_DEVICE_CAPS_INDEX) -> u32 {
    // SAFETY: `dc` is a live context; GetDeviceCaps only reads.
    let v = unsafe { GetDeviceCaps(dc.0, what as i32) };
    v.max(0) as u32
}

/// What the context says of its page: the printable area, the resolution; and the paper's
/// whole height.
fn page_of(dc: &Dc) -> Result<(PageInfo, u32), SpoolError> {
    let page = PageInfo {
        printable_w: device_cap(dc, HORZRES),
        printable_h: device_cap(dc, VERTRES),
        dpi_x: device_cap(dc, LOGPIXELSX),
        dpi_y: device_cap(dc, LOGPIXELSY),
        custom_length: false,
    };
    if page.printable_w == 0 || page.printable_h == 0 || page.dpi_x == 0 || page.dpi_y == 0 {
        return Err(SpoolError::new(
            "GetDeviceCaps",
            0,
            format!(
                "the driver reports a printable area of {} x {} px at {} x {} dpi",
                page.printable_w, page.printable_h, page.dpi_x, page.dpi_y
            ),
        ));
    }
    let physical_h = device_cap(dc, PHYSICALHEIGHT).max(page.printable_h);
    Ok((page, physical_h))
}

/// A font of `face` (NUL-terminated UTF-16), `w` × `h` pixels (the cell height, as a positive
/// height asks), regular or bold: fixed pitch, not antialiased, TrueType preferred.
fn font(face: &[u16], w: u32, h: u32, bold: bool) -> Result<Gdi, SpoolError> {
    let weight = if bold { FW_BOLD } else { FW_NORMAL };
    // SAFETY: `face` is NUL-terminated (a settings name is at most 31 units: LF_FACESIZE) and
    // outlives the call; the other arguments are plain numbers.
    let f = unsafe {
        CreateFontW(
            h as i32,
            w as i32,
            0,
            0,
            weight as i32,
            0,
            0,
            0,
            u32::from(DEFAULT_CHARSET),
            u32::from(OUT_TT_PRECIS),
            u32::from(CLIP_DEFAULT_PRECIS),
            u32::from(NONANTIALIASED_QUALITY),
            u32::from(FIXED_PITCH | FF_MODERN),
            face.as_ptr(),
        )
    };
    if f.is_null() {
        return Err(last_error("CreateFontW"));
    }
    Ok(Gdi(f))
}

/// The face Windows gives `dc` for a font asked as `asked`.
fn face_given(dc: HDC, asked: &str) -> Result<String, SpoolError> {
    let name = wide("CreateFontW", asked)?;
    let f = font(&name, 10, 22, false)?;
    let _selected = select(dc, f.0)?;
    let mut buf = [0u16; 64];
    // SAFETY: `dc` is live with the font selected; `buf` has room for 64 units.
    let n = unsafe { GetTextFaceW(dc, buf.len() as i32, buf.as_mut_ptr()) };
    if n <= 0 {
        return Err(last_error("GetTextFaceW"));
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Ok(String::from_utf16_lossy(&buf[..end]))
}

/// The face to draw with: the settings' (as Windows gives it), else the first of [`FACES`]
/// Windows has — else what it gives for the last of them.
fn resolve_face(dc: HDC, font: Option<&str>) -> Result<String, SpoolError> {
    if let Some(f) = font {
        return face_given(dc, f);
    }
    let mut given = String::new();
    for f in FACES {
        given = face_given(dc, f)?;
        if given.eq_ignore_ascii_case(f) {
            break;
        }
    }
    Ok(given)
}

fn measure(
    printer: &str,
    wanted_length: Option<u32>,
    font: Option<&str>,
    port: Port,
) -> Result<Measured, DrawError> {
    let handle = PrinterHandle::open(printer).map_err(failed(DrawStep::Open))?;
    if port == Port::Checked {
        let name = port_of(&handle).map_err(failed(DrawStep::Open))?;
        if let Some(why) = prompting_port(&name) {
            return Err(DrawError::Refused(why));
        }
    }
    let name = wide("DocumentPropertiesW", printer).map_err(failed(DrawStep::Settings))?;
    let mut dm = devmode(&handle, &name, wanted_length).map_err(failed(DrawStep::Settings))?;
    let dc = printer_dc(&name, &mut dm).map_err(failed(DrawStep::Context))?;
    let (page, physical_h) = page_of(&dc).map_err(failed(DrawStep::Context))?;
    let face = resolve_face(dc.0, font).map_err(failed(DrawStep::Font))?;
    Ok(Measured {
        page,
        physical_h,
        face,
    })
}

fn draw(
    printer: &str,
    document: &str,
    wanted_length: Option<u32>,
    plan: &Plan,
    face: &str,
    go_on: &dyn Fn() -> bool,
    output: Output,
) -> Result<u32, DrawError> {
    let handle = PrinterHandle::open(printer).map_err(failed(DrawStep::Open))?;
    let file: Option<Vec<u16>> = match output {
        Output::Port => {
            let port = port_of(&handle).map_err(failed(DrawStep::Open))?;
            if let Some(why) = prompting_port(&port) {
                return Err(DrawError::Refused(why));
            }
            None
        }
        Output::File(path) => Some(wide("StartDocW", path).map_err(failed(DrawStep::StartDoc))?),
    };
    let name = wide("DocumentPropertiesW", printer).map_err(failed(DrawStep::Settings))?;
    let mut dm = devmode(&handle, &name, wanted_length).map_err(failed(DrawStep::Settings))?;
    let dc = printer_dc(&name, &mut dm).map_err(failed(DrawStep::Context))?;
    if !go_on() {
        return Err(DrawError::Abandoned);
    }
    let doc_name = wide("StartDocW", document).map_err(failed(DrawStep::StartDoc))?;
    let info = DOCINFOW {
        cbSize: size_of::<DOCINFOW>() as i32,
        lpszDocName: doc_name.as_ptr(),
        lpszOutput: file.as_ref().map_or(ptr::null(), |f| f.as_ptr()),
        lpszDatatype: ptr::null(),
        fwType: 0,
    };
    // SAFETY: `dc` is the printer's live context; `info` is a DOCINFOW whose strings are
    // NUL-terminated and outlive the call (no output file outside the tests: the port).
    let job = unsafe { StartDocW(dc.0, &info) };
    if job <= 0 {
        return Err(failed(DrawStep::StartDoc)(last_error("StartDocW")));
    }
    let doc = Started {
        dc: dc.0,
        doc: true,
        open: true,
    };
    for (i, cmds) in plan.cmds.split(|c| matches!(c, Cmd::PageBreak)).enumerate() {
        let number = i as u32 + 1;
        // SAFETY: a document is started on this live context and no page is open.
        if unsafe { StartPage(dc.0) } <= 0 {
            return Err(failed(DrawStep::StartPage(number))(last_error("StartPage")));
        }
        let page = Started {
            dc: dc.0,
            doc: false,
            open: true,
        };
        execute(dc.0, cmds, face)?;
        page.end().map_err(failed(DrawStep::EndPage))?;
    }
    doc.end().map_err(failed(DrawStep::EndDoc))?;
    Ok(job as u32)
}

/// Draw `cmds` (one page's) on `dc` with the face `face`: each text run in a font of its cell
/// (made once, kept for the other runs of that cell), every character with an advance of exactly
/// its cell's width; each rectangle black, whole pixels. The context's own font is put back
/// before the fonts are deleted.
fn execute(dc: HDC, cmds: &[Cmd], face: &str) -> Result<(), DrawError> {
    let draw_failed = failed(DrawStep::Draw);
    let face = wide("CreateFontW", face).map_err(&draw_failed)?;
    // SAFETY: `dc` is live; this only sets its text background mode.
    unsafe { SetBkMode(dc, TRANSPARENT as i32) };
    // Declared before `own`, so dropped after it: the context's own font is put back first.
    let mut fonts: Vec<((bool, u32, u32), Gdi)> = Vec::new();
    let mut own: Option<Selected> = None;
    for cmd in cmds {
        match cmd {
            Cmd::Text {
                x,
                y,
                cell_w,
                cell_h,
                bold,
                white,
                text,
            } => {
                // SAFETY: `dc` is live; this only sets its text colour.
                unsafe { SetTextColor(dc, if *white { 0x00FF_FFFF } else { 0 }) };
                let fb = font_box(*cell_w, *cell_h);
                let key = (*bold, fb.w, fb.h);
                let f = match fonts.iter().find(|(k, _)| *k == key) {
                    Some((_, f)) => f.0,
                    None => {
                        let made = font(&face, fb.w, fb.h, *bold).map_err(&draw_failed)?;
                        let f = made.0;
                        fonts.push((key, made));
                        f
                    }
                };
                if own.is_none() {
                    own = Some(select(dc, f).map_err(&draw_failed)?);
                } else {
                    // SAFETY: `dc` is live and `f` a live font; the object it replaces is one
                    // of ours (the context's own is kept in `own`).
                    let old = unsafe { SelectObject(dc, f) };
                    if select_failed(old) {
                        let e = SpoolError::new("SelectObject", 0, "the font was not selected");
                        return Err(draw_failed(e));
                    }
                }
                let units: Vec<u16> = text.encode_utf16().collect();
                // One advance per character: the layout gave only characters of one UTF-16
                // unit (up to U+FFFF).
                let advances = vec![*cell_w as i32; units.len()];
                // SAFETY: `dc` is live with the font selected; `units` and `advances` have the
                // same length, which is the count given; no clipping rectangle.
                let ok = unsafe {
                    ExtTextOutW(
                        dc,
                        (x + fb.dx) as i32,
                        (y + fb.dy) as i32,
                        0,
                        ptr::null(),
                        units.as_ptr(),
                        units.len() as u32,
                        advances.as_ptr(),
                    )
                };
                if ok == 0 {
                    return Err(draw_failed(last_error("ExtTextOutW")));
                }
            }
            Cmd::Rect { x, y, w, h } => {
                // SAFETY: `dc` is live; BLACKNESS fills the rectangle without a brush.
                let ok =
                    unsafe { PatBlt(dc, *x as i32, *y as i32, *w as i32, *h as i32, BLACKNESS) };
                if ok == 0 {
                    return Err(draw_failed(last_error("PatBlt")));
                }
            }
            // The caller splits the plan into pages.
            Cmd::PageBreak => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! The executor on real pixels: a memory device context holding a monochrome bitmap of the
    //! page's size, drawn on by [`execute`] and read back. And the end-to-end path into a file
    //! through Windows' own "print to PDF" printer, when the computer has one.

    use super::*;
    use crate::caps::Capabilities;
    use crate::plan::{metrics, plan, qr_matrix, Grid, Metrics};
    use crate::render::drawing_layout;
    use print_contract::{Align, Base, Item, Size};
    use windows_sys::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, GdiFlush, GetCurrentObject, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, OBJ_FONT, RGBQUAD, WHITENESS,
    };

    /// A monochrome DIB's header with its two colours: 0 black, 1 white.
    #[repr(C)]
    struct MonoInfo {
        header: BITMAPINFOHEADER,
        colors: [RGBQUAD; 2],
    }

    /// A white page of `w` × `h` pixels in a memory context. Field order is drop order: the
    /// bitmap is put out of the context, then deleted, then the context deleted.
    struct Canvas {
        _selected: Selected,
        _bitmap: Gdi,
        dc: Dc,
        bits: *const u8,
        w: u32,
        h: u32,
    }

    impl Canvas {
        fn new(w: u32, h: u32) -> Canvas {
            // SAFETY: a memory context compatible with the screen; no other argument.
            let dc = Dc(unsafe { CreateCompatibleDC(ptr::null_mut()) });
            assert!(!dc.0.is_null(), "CreateCompatibleDC");
            let white = RGBQUAD {
                rgbBlue: 255,
                rgbGreen: 255,
                rgbRed: 255,
                rgbReserved: 0,
            };
            let black = RGBQUAD {
                rgbBlue: 0,
                rgbGreen: 0,
                rgbRed: 0,
                rgbReserved: 0,
            };
            let info = MonoInfo {
                header: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    // Negative: the rows top-down.
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 1,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 2,
                    biClrImportant: 2,
                },
                colors: [black, white],
            };
            let mut bits: *mut core::ffi::c_void = ptr::null_mut();
            // SAFETY: `info` is a BITMAPINFO with its two colours; `bits` receives the
            // pixels' address, valid while the bitmap lives.
            let bmp = unsafe {
                CreateDIBSection(
                    dc.0,
                    (&info as *const MonoInfo).cast::<BITMAPINFO>(),
                    DIB_RGB_COLORS,
                    &mut bits,
                    ptr::null_mut(),
                    0,
                )
            };
            assert!(!bmp.is_null() && !bits.is_null(), "CreateDIBSection");
            let bitmap = Gdi(bmp);
            let selected = select(dc.0, bitmap.0).expect("the bitmap selected");
            // SAFETY: the context is live with the bitmap selected.
            assert!(unsafe { PatBlt(dc.0, 0, 0, w as i32, h as i32, WHITENESS) } != 0);
            Canvas {
                _selected: selected,
                _bitmap: bitmap,
                dc,
                bits: bits as *const u8,
                w,
                h,
            }
        }

        fn draw(&self, cmds: &[Cmd], face: &str) {
            execute(self.dc.0, cmds, face).expect("drawn");
            // SAFETY: no argument; it only makes GDI finish what this thread asked of it, so the
            // bitmap's pixels are there to read.
            unsafe { GdiFlush() };
        }

        /// Whether the pixel is black.
        fn ink(&self, x: u32, y: u32) -> bool {
            assert!(x < self.w && y < self.h, "({x}, {y}) is off the canvas");
            let stride = self.w.div_ceil(32) as usize * 4;
            // SAFETY: the bitmap lives as long as the canvas; its rows are top-down, each a
            // whole number of 32-bit words; (x, y) is inside it; GDI finished drawing (`draw`).
            let byte = unsafe { *self.bits.add(y as usize * stride + x as usize / 8) };
            byte & (0x80 >> (x % 8)) == 0
        }

        fn ink_count(&self, x0: u32, y0: u32, x1: u32, y1: u32) -> usize {
            (y0..y1)
                .flat_map(|y| (x0..x1).map(move |x| (x, y)))
                .filter(|&(x, y)| self.ink(x, y))
                .count()
        }

        /// The picture inside a rectangle, as rows of ink.
        fn picture(&self, x0: u32, y0: u32, x1: u32, y1: u32) -> Vec<Vec<bool>> {
            (y0..y1)
                .map(|y| (x0..x1).map(|x| self.ink(x, y)).collect())
                .collect()
        }
    }

    /// The face the tests draw with: the first of the service's that this computer has.
    fn face() -> String {
        let c = Canvas::new(8, 8);
        resolve_face(c.dc.0, None).expect("a face")
    }

    fn text(x: u32, y: u32, cell_w: u32, cell_h: u32, bold: bool, t: &str) -> Cmd {
        Cmd::Text {
            x,
            y,
            cell_w,
            cell_h,
            bold,
            white: false,
            text: t.into(),
        }
    }

    #[test]
    fn white_letters_are_left_out_of_their_black_ground() {
        let mut letters = text(0, 0, 12, 24, false, "WMШ");
        if let Cmd::Text { white, .. } = &mut letters {
            *white = true;
        }
        let ground = Cmd::Rect {
            x: 0,
            y: 0,
            w: 36,
            h: 24,
        };
        // Black letters after white ones: the colour is each command's own.
        let after = text(0, 24, 12, 24, false, "WMШ");
        let c = Canvas::new(64, 48);
        c.draw(&[ground, letters, after], &face());
        let black = c.ink_count(0, 24, 64, 48);
        assert!(black > 0);
        assert_eq!(c.ink_count(0, 0, 64, 24), 36 * 24 - black);
    }

    const UKRAINIAN: &str = "АБВГҐДЕЄЖЗИІЇЙКЛМНОПРСТУФХЦЧШЩЬЮЯабвгґдеєжзиіїйклмнопрстуфхцчшщьюя";

    #[test]
    fn a_qrs_modules_read_back_from_the_pixels_are_the_encoders_matrix() {
        let data = "https://example.com/r/1042?Чек=17";
        let caps = Capabilities::for_driver(Base::Mm80, None).unwrap();
        let l = drawing_layout(
            &[Item::Qr {
                data: data.into(),
                size: None,
            }],
            &caps,
        )
        .unwrap();
        let page = PageInfo {
            printable_w: 576,
            printable_h: 0,
            dpi_x: 203,
            dpi_y: 203,
            custom_length: true,
        };
        let grid = Grid {
            chars_per_line: 48,
            margin_left: 0,
            margin_right: 0,
        };
        let p = plan(&l, &page, &grid).unwrap();
        let c = Canvas::new(576, p.length);
        c.draw(&p.cmds, &face());
        let code = qr_matrix(data).unwrap();
        let (n, m) = (code.width, 6);
        let (qx, qy) = ((576 - n * m) / 2, 4 * m);
        for row in 0..n {
            for col in 0..n {
                let (x, y) = (qx + col * m + m / 2, qy + row * m + m / 2);
                assert_eq!(c.ink(x, y), code.dark(col, row), "module ({col}, {row})");
            }
        }
        // Sharp: every pixel of a module is the module's colour; the quiet zone is white.
        for row in 0..n {
            for col in 0..n {
                let want = code.dark(col, row);
                let (x0, y0) = (qx + col * m, qy + row * m);
                let ink = c.ink_count(x0, y0, x0 + m, y0 + m);
                assert_eq!(ink, if want { 36 } else { 0 }, "module ({col}, {row})");
            }
        }
        assert_eq!(c.ink_count(0, 0, 576, qy), 0, "the quiet zone above");
        assert_eq!(
            c.ink_count(0, qy + n * m, 576, p.length),
            0,
            "the quiet zone below"
        );
    }

    /// Lines of every letter of `letters`, one in every other cell, alternating from line to
    /// line (so that ink leaking into a neighbouring cell, beside or below, lands in an empty
    /// one): the commands, and where each letter is (line, cell).
    fn letters_in_cells(
        letters: &str,
        cells: usize,
        cell: (u32, u32),
    ) -> (Vec<Cmd>, Vec<(char, u32, u32)>) {
        let (cw, ch) = cell;
        let mut cmds = Vec::new();
        let mut at = Vec::new();
        let chars: Vec<char> = letters.chars().collect();
        for (line, chunk) in chars.chunks(cells / 2).enumerate() {
            let odd = line % 2 == 1;
            let mut s = String::new();
            for (i, &c) in chunk.iter().enumerate() {
                if odd {
                    s.push(' ');
                }
                s.push(c);
                if !odd {
                    s.push(' ');
                }
                at.push((c, line as u32, (2 * i + usize::from(odd)) as u32));
            }
            cmds.push(text(0, line as u32 * ch, cw, ch, false, s.trim_end()));
        }
        (cmds, at)
    }

    #[test]
    fn every_letters_ink_lies_in_its_own_cell_and_no_two_letters_look_alike() {
        // Every Ukrainian letter, both cases; then the widest Latin letters and signs, apart
        // (Latin `M` is drawn like Cyrillic `М` on purpose).
        ink_in_own_cells(UKRAINIAN);
        ink_in_own_cells("WMQ@%#&0");
    }

    /// The signs a Ukrainian receipt prints besides letters (the face may lack them: then
    /// Windows takes them from another font, and they must still keep to their cells).
    #[test]
    fn the_hryvnia_and_number_signs_keep_to_their_cells() {
        ink_in_own_cells("₴№€§«»");
    }

    /// Draw `letters` one in every other cell: every pixel of ink is in a cell of a letter,
    /// every letter leaves ink, and no two of them give the same picture.
    fn ink_in_own_cells(letters: &str) {
        let (cw, ch) = (12, 24);
        let (cmds, at) = letters_in_cells(letters, 48, (cw, ch));
        let lines = cmds.len() as u32;
        // One cell wider and one line higher than the grid: ink past the grid would show.
        let c = Canvas::new(48 * cw + cw, (lines + 1) * ch);
        c.draw(&cmds, &face());
        let mut letter_at = std::collections::HashMap::new();
        for &(l, line, cell) in &at {
            letter_at.insert((line, cell), l);
        }
        for y in 0..c.h {
            for x in 0..c.w {
                if c.ink(x, y) {
                    let (line, cell) = (y / ch, x / cw);
                    assert!(
                        letter_at.contains_key(&(line, cell)),
                        "ink at ({x}, {y}): line {line}, cell {cell} has no letter"
                    );
                }
            }
        }
        // Every letter leaves ink, and no two different letters give the same picture.
        let mut seen: Vec<(char, Vec<Vec<bool>>)> = Vec::new();
        for &(l, line, cell) in &at {
            let pic = c.picture(cell * cw, line * ch, (cell + 1) * cw, (line + 1) * ch);
            assert!(pic.iter().flatten().any(|&p| p), "{l:?} left no ink");
            if let Some((other, _)) = seen.iter().find(|(_, p)| *p == pic) {
                panic!("{l:?} and {other:?} look the same");
            }
            seen.push((l, pic));
        }
    }

    #[test]
    fn a_bold_run_has_more_ink_than_the_same_run_regular() {
        let run = "Хліб житній WMШ 25.00";
        let c = Canvas::new(576, 48);
        c.draw(
            &[
                text(0, 0, 12, 24, false, run),
                text(0, 24, 12, 24, true, run),
            ],
            &face(),
        );
        let regular = c.ink_count(0, 0, 576, 24);
        let bold = c.ink_count(0, 24, 576, 48);
        assert!(regular > 0);
        assert!(bold > regular, "bold {bold} ink pixels, regular {regular}");
    }

    #[test]
    fn a_double_run_takes_twice_the_cells_both_ways() {
        let c = Canvas::new(576, 96);
        // A normal run first: the double run must get a font of its own.
        c.draw(
            &[
                text(0, 0, 12, 24, false, "ЖW"),
                text(0, 24, 24, 48, false, "ЖW"),
            ],
            &face(),
        );
        // Normal: two cells, one line.
        assert!(c.ink_count(12, 0, 24, 24) > 0);
        assert_eq!(c.ink_count(24, 0, 576, 24), 0);
        // Double: the second letter in cells 2-3 (x 24..48), the lower half of the line too.
        assert!(c.ink_count(36, 24, 48, 72) > 0, "no ink in the 4th cell");
        assert!(c.ink_count(0, 48, 48, 72) > 0, "no ink in the lower half");
        assert_eq!(c.ink_count(48, 24, 576, 96), 0, "ink past 4 cells");
        assert_eq!(c.ink_count(0, 72, 576, 96), 0, "ink below the double line");
        // About four times the ink of the same letters at normal size.
        let normal = c.ink_count(0, 0, 576, 24);
        let double = c.ink_count(0, 24, 576, 72);
        assert!(double > 3 * normal, "double {double}, normal {normal}");
    }

    fn rule_plan(margin_left: u16) -> (crate::plan::Plan, Metrics) {
        let caps = Capabilities::for_driver(Base::Mm80, None).unwrap();
        let items = vec![
            Item::Text {
                text: "Хліб".into(),
                align: Align::Left,
                bold: false,
                size: Size::Normal,
            },
            Item::Rule { ch: "-".into() },
            Item::Pair {
                left: "Хліб".into(),
                right: "25.00".into(),
                bold: true,
            },
            Item::Qr {
                data: "1".into(),
                size: None,
            },
        ];
        let page = PageInfo {
            printable_w: 600,
            printable_h: 0,
            dpi_x: 203,
            dpi_y: 203,
            custom_length: true,
        };
        let grid = Grid {
            chars_per_line: 48,
            margin_left,
            margin_right: 0,
        };
        let l = drawing_layout(&items, &caps).unwrap();
        let p = plan(&l, &page, &grid).unwrap();
        let m = metrics(&page, &grid).unwrap();
        (p, m)
    }

    #[test]
    fn a_rule_spans_exactly_the_grid() {
        let (p, m) = rule_plan(0);
        // 600 px, 48 a line: 12 px cells, the grid from 12 to 588.
        assert_eq!((m.grid_x, m.grid_w), (12, 576));
        let c = Canvas::new(600, p.length);
        c.draw(&p.cmds, &face());
        let Some(&Cmd::Rect { y, h, .. }) = p.cmds.iter().find(|c| matches!(c, Cmd::Rect { .. }))
        else {
            panic!("no rule in {:?}", p.cmds)
        };
        for row in y..y + h {
            for x in 0..600 {
                assert_eq!(c.ink(x, row), (12..588).contains(&x), "({x}, {row})");
            }
        }
    }

    #[test]
    fn margins_move_everything_by_the_right_number_of_pixels() {
        let (a, ma) = rule_plan(0);
        // 1.5 mm at 203 dpi = 12 px; 588 px left: 12 px cells again, 12 over, half each side.
        let (b, mb) = rule_plan(15);
        assert_eq!((ma.cell_w, mb.cell_w), (12, 12));
        assert_eq!((ma.grid_x, mb.grid_x), (12, 18));
        let shift = 6;
        let f = face();
        let ca = Canvas::new(600, a.length);
        ca.draw(&a.cmds, &f);
        let cb = Canvas::new(600, b.length);
        cb.draw(&b.cmds, &f);
        assert!(ca.ink_count(0, 0, 600, a.length) > 0);
        for y in 0..a.length {
            for x in 0..600 - shift {
                assert_eq!(cb.ink(x + shift, y), ca.ink(x, y), "({x}, {y})");
            }
            for x in 0..shift {
                assert!(!cb.ink(x, y), "({x}, {y}) left of the moved grid");
            }
        }
    }

    #[test]
    fn the_contexts_own_font_is_put_back_and_the_fonts_deleted() {
        let c = Canvas::new(576, 72);
        // SAFETY: the context is live; GetCurrentObject only reads.
        let before = unsafe { GetCurrentObject(c.dc.0, OBJ_FONT as u32) };
        c.draw(
            &[
                text(0, 0, 12, 24, false, "a"),
                text(0, 24, 12, 24, true, "b"),
                text(0, 48, 24, 24, false, "c"),
            ],
            &face(),
        );
        // SAFETY: as above.
        let after = unsafe { GetCurrentObject(c.dc.0, OBJ_FONT as u32) };
        assert!(!before.is_null());
        assert_eq!(after, before, "a font of the drawing is still selected");
    }

    #[test]
    fn the_face_is_the_first_of_the_services_that_windows_has_and_a_named_one_is_asked_for() {
        let c = Canvas::new(8, 8);
        let given = resolve_face(c.dc.0, None).unwrap();
        eprintln!("the face Windows gives: {given:?}");
        assert!(
            FACES.iter().any(|f| f.eq_ignore_ascii_case(&given)),
            "{given:?} is none of {FACES:?}"
        );
        let courier = resolve_face(c.dc.0, Some("Courier New")).unwrap();
        assert_eq!(courier, "Courier New");
    }

    /// The service's GDI path into a file instead of the port: what a "print to a file" printer
    /// needs to print without its dialog. These tests only — never a setting.
    struct IntoFile(String);

    impl Drawer for IntoFile {
        fn measure(
            &self,
            printer: &str,
            wanted_length: Option<u32>,
            font: Option<&str>,
        ) -> Result<Measured, DrawError> {
            measure(printer, wanted_length, font, Port::NotChecked)
        }

        fn draw(
            &self,
            printer: &str,
            document: &str,
            wanted_length: Option<u32>,
            plan: &Plan,
            face: &str,
            go_on: &dyn Fn() -> bool,
        ) -> Result<u32, DrawError> {
            draw(
                printer,
                document,
                wanted_length,
                plan,
                face,
                go_on,
                Output::File(&self.0),
            )
        }
    }

    /// The whole job through a real driver: `print_job` (measure; ask for a page as long as the
    /// job; measure again; plan; draw) on Windows' own "Microsoft Print to PDF" printer when this
    /// computer has it, into a file (a file given to `StartDocW` means no dialog). The PDF must
    /// have as many pages as the plan.
    #[test]
    fn a_job_drawn_through_the_print_to_pdf_driver_into_a_file() {
        let printers = crate::winspool::system_printers().expect("the system's printers");
        let names: Vec<String> = printers
            .iter()
            .map(|p| format!("{} [{}] on {}", p.name, p.driver, p.port))
            .collect();
        eprintln!("the printers of this computer: {names:#?}");
        let Some(pdf) = printers
            .iter()
            .find(|p| p.driver.eq_ignore_ascii_case("Microsoft Print To PDF"))
        else {
            eprintln!(
                "no printer with the \"Microsoft Print To PDF\" driver here: that a real driver \
                 puts the service's page on paper stays unproven on this computer"
            );
            return;
        };
        let m = measure(&pdf.name, None, None, Port::NotChecked).expect("measured");
        eprintln!(
            "Print to PDF's page: {:?}, paper height {} px, face {:?}",
            m.page, m.physical_h, m.face
        );
        let caps = Capabilities::for_driver(Base::Mm80, None).unwrap();
        let items = crate::driver::test_sheet(
            "pdf",
            &caps,
            &crate::config::DriverSettings {
                printer: pdf.name.clone(),
                font: None,
                margin_left: 0,
                margin_right: 0,
            },
            Err("a test"),
        );
        let l = drawing_layout(&items, &caps).unwrap();
        let grid = Grid {
            chars_per_line: 48,
            margin_left: 0,
            margin_right: 0,
        };
        let dir = std::env::temp_dir().join(format!("print-service-pdf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sheet.pdf");
        let path = file.to_string_lossy().to_string();
        let drawer = IntoFile(path.clone());
        let done =
            crate::driver::print_job(&drawer, &pdf.name, "ps-test-pdf", &l, &grid, None, &|| true)
                .expect("drawn into the file");
        let need = plan(
            &l,
            &PageInfo {
                custom_length: true,
                ..m.page
            },
            &grid,
        )
        .unwrap()
        .length;
        eprintln!(
            "Print to PDF: the job needs {need} px; drawn on {:?} (paper {} px): {} pages, \
             a page as long as the job {}",
            done.measured.page,
            done.measured.physical_h,
            done.pages,
            if done.pages == 1 && need > m.page.printable_h {
                "granted"
            } else {
                "not granted (or not needed)"
            }
        );
        let job = done.queue_job;
        // The spooler writes the file after EndDoc: wait for it.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let bytes = loop {
            let b = std::fs::read(&file).unwrap_or_default();
            if b.ends_with(b"%%EOF") || b.ends_with(b"%%EOF\n") || b.ends_with(b"%%EOF\r\n") {
                break b;
            }
            assert!(
                std::time::Instant::now() < until,
                "no whole PDF in {path} ({} bytes)",
                b.len()
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
        };
        assert!(
            bytes.starts_with(b"%PDF-"),
            "not a PDF: {:?}",
            &bytes[..bytes.len().min(16)]
        );
        let count = |needle: &[u8]| bytes.windows(needle.len()).filter(|w| *w == needle).count();
        // Page objects: "/Type /Page" (or without the space), less the one page tree "/Pages".
        let pages = count(b"/Type /Page") + count(b"/Type/Page")
            - count(b"/Type /Pages")
            - count(b"/Type/Pages");
        eprintln!(
            "Print to PDF: job {job}, {} bytes, {} pages planned, {pages} page objects in the PDF",
            bytes.len(),
            done.pages,
        );
        assert_eq!(pages, done.pages as usize, "the PDF's pages and the plan's");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
