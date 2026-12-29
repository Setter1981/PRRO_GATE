//! A Windows printer whose driver draws the page (`windows_driver`) — everything but the Windows
//! calls, compiled and tested on every platform.
//!
//! * [`Drawer`] — the seam: measure a printer's page (what its driver gives, the font Windows
//!   gives), draw a [`Plan`] on it as one document. On Windows it is GDI (`wingdi::WinGdi`, the
//!   crate's second `unsafe` module); tests give a fake.
//! * [`print_job`] — one job, in order: measure the driver's page; if the job is longer, ask the
//!   driver for a page as long as the job and measure again (a driver that keeps its own length
//!   gets the job page by page); plan ([`crate::plan`]); draw. Blocking: the device runs it off
//!   the async runtime.
//! * [`WindowsDriver`] — the [`Device`]: `print_job` in ONE blocking call under the write
//!   timeout, at most one in flight per printer (a next job while one is still blocked fails at
//!   once and is not drawn; a job the service stopped waiting for is not started if its document
//!   had not been started, and is finished if it had). The printer's state (its status flags) and
//!   the `wait` follow-up in the Windows queue are those of `windows_raw`: the same spooler views.
//! * [`test_sheet`] — what the driver said of its page, on paper.
//!
//! What it never does: show a dialog (nothing that prompts is called; a printer whose port would
//! ask for a file name is refused — [`prompting_port`]), change the system's default printer (it
//! is read only for an entry that says `@default`, at every job), cancel or remove a job
//! ([`DrawError`]'s note on `AbortDoc`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use print_contract::v2::{Status, StuckJob};
use print_contract::{reason, Align, Base, DriverPage, Item, Outcome, Size};

use crate::caps::Capabilities;
use crate::config::{DriverSettings, DEFAULT_PRINTER};
use crate::device::{Device, DeviceError, DeviceFuture, Handover, LookedAtQueue, QueueJob};
use crate::plan::{font_box, metrics, plan, px_to_mm, Grid, Metrics, PageInfo, Plan, PlanError};
use crate::render::{ruler_tens, ruler_units, Layout, Refusal};
use crate::spooler::{
    off_runtime, Chosen, InFlight, SpoolError, Spooler, Stopped, WindowsRaw, READS_IN_FLIGHT,
};
use crate::windows_queue::{Fate, Watched};

/// The monospace faces tried, in order, when the settings name none: Consolas (Windows Vista
/// on), Lucida Console and Courier New (every Windows since the 1990s).
pub const FACES: [&str; 3] = ["Consolas", "Lucida Console", "Courier New"];

/// The longest paper a DEVMODE can ask for: `dmPaperLength` is a 16-bit count of tenths of a
/// millimetre (3.27 m). A longer job goes on pages of this length.
pub const LONGEST_PAPER: u32 = i16::MAX as u32;

/// Paper asked beyond the job's length, in tenths of a millimetre (2 mm): a driver that rounds
/// the length down to its own units still gives a page that holds the job.
pub const LENGTH_SLACK: u32 = 20;

/// What [`Drawer::measure`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Measured {
    /// The page as the driver gave it (`custom_length` is false here: the device decides it).
    pub page: PageInfo,
    /// The paper's whole height (`PHYSICALHEIGHT`), in pixels: the printable height and the
    /// margins the driver keeps above and below it.
    pub physical_h: u32,
    /// The face Windows gave for the font asked (`GetTextFaceW`).
    pub face: String,
}

/// The steps of measuring and drawing, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawStep {
    /// `OpenPrinterW` (to read the printer's port and its DEVMODE).
    Open,
    /// `DocumentPropertiesW`: the driver's settings for a new document (the paper length).
    Settings,
    /// `CreateDCW` and `GetDeviceCaps`: the driver's device context and its page.
    Context,
    /// `CreateFontW` / `SelectObject` / `GetTextFaceW`.
    Font,
    /// `StartDocW`: the document (the job in the queue) begins.
    StartDoc,
    /// `StartPage` of page `n` (from 1).
    StartPage(u32),
    /// Drawing (`ExtTextOutW`, `PatBlt`).
    Draw,
    /// `EndPage`.
    EndPage,
    /// `EndDoc`: when it succeeds, the queue has the whole job.
    EndDoc,
}

/// The reason code of a job that failed at `step`: before the document's first page began, the
/// printer could not be reached (`device_connect`); from then on a part of the job may be in the
/// queue (`device_write`).
pub fn reason_for_draw_step(step: DrawStep) -> &'static str {
    match step {
        DrawStep::Open
        | DrawStep::Settings
        | DrawStep::Context
        | DrawStep::Font
        | DrawStep::StartDoc
        | DrawStep::StartPage(1) => reason::DEVICE_CONNECT,
        DrawStep::StartPage(_) | DrawStep::Draw | DrawStep::EndPage | DrawStep::EndDoc => {
            reason::DEVICE_WRITE
        }
    }
}

/// Why a measure or a drawing did not end with the whole document in the queue.
///
/// A document that had been started is always ended (`EndPage`, `EndDoc`), never aborted:
/// `AbortDoc` "stops the current print job and erases everything drawn since the last call to
/// StartDoc" — it would remove the job from the queue, which the service never does. So what was
/// drawn before a failure may still print, as with `windows_raw`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrawError {
    /// A call failed.
    Failed { step: DrawStep, error: SpoolError },
    /// The service does not print on this printer; why.
    Refused(String),
    /// The service had stopped waiting before the document was started: nothing was started.
    Abandoned,
}

/// The driver of a Windows printer, as the service uses it. Every call blocks; the service calls
/// them off the async runtime and bounds the wait.
pub trait Drawer: Send + Sync + 'static {
    /// The page of `printer`'s driver for a new document — as the driver sets it
    /// (`wanted_length` `None`), or asked for a paper `wanted_length` tenths of a millimetre long
    /// (the width as the driver has it) — and the face Windows gives for `font` (`None`: the
    /// first of [`FACES`] that exists).
    fn measure(
        &self,
        printer: &str,
        wanted_length: Option<u32>,
        font: Option<&str>,
    ) -> Result<Measured, DrawError>;

    /// Draw `plan` with the face `face` as one document named `document` on a page asked as
    /// [`Drawer::measure`] asked it; the queue's job number when the queue has the whole
    /// document. `go_on` is asked once, before the document is started: `false` → nothing is
    /// started ([`DrawError::Abandoned`]).
    fn draw(
        &self,
        printer: &str,
        document: &str,
        wanted_length: Option<u32>,
        plan: &Plan,
        face: &str,
        go_on: &dyn Fn() -> bool,
    ) -> Result<u32, DrawError>;
}

/// The driver seam of this build: Windows GDI.
#[cfg(windows)]
pub fn system() -> Option<Arc<dyn Drawer>> {
    Some(Arc::new(crate::wingdi::WinGdi))
}

/// The driver seam of this build: none (only the Windows build has one).
#[cfg(not(windows))]
pub fn system() -> Option<Arc<dyn Drawer>> {
    None
}

/// Why a printer with this port is not printed to: a port that asks for a file name (`FILE:`,
/// and `PORTPROMPT:`, the port of Windows' own "print to a file" printers such as Microsoft
/// Print to PDF) would open a dialog — on a computer where nobody may be looking, or with no
/// desktop at all. `None`: the port is fine.
pub fn prompting_port(port: &str) -> Option<String> {
    let p = port.trim();
    if p.eq_ignore_ascii_case("FILE:") || p.eq_ignore_ascii_case("PORTPROMPT:") {
        Some(format!(
            "its port {p} asks for a file name for every job (a dialog); give the printer a \
             port that prints (USB, a network port)"
        ))
    } else {
        None
    }
}

/// The paper length to ask the driver for, in tenths of a millimetre: the job's `need_px` and
/// the margins the driver keeps (the paper's height less the printable height of `m`), rounded
/// up, and [`LENGTH_SLACK`]; at most [`LONGEST_PAPER`].
pub fn wanted_length(need_px: u32, m: &Measured) -> u32 {
    let margins = m.physical_h.saturating_sub(m.page.printable_h);
    let px = u64::from(need_px) + u64::from(margins);
    let tenths = (px * 254).div_ceil(u64::from(m.page.dpi_y.max(1))) + u64::from(LENGTH_SLACK);
    tenths.min(u64::from(LONGEST_PAPER)) as u32
}

/// The page a printer is planned on at acceptance before its driver has been asked: the base's
/// usual printable width (48 / 72 mm) at 203 dpi, as long as the job.
pub fn nominal_page(base: Base) -> PageInfo {
    let printable_w = match base {
        Base::Mm58 => 384,
        Base::Mm80 => 576,
    };
    PageInfo {
        printable_w,
        printable_h: 0,
        dpi_x: 203,
        dpi_y: 203,
        custom_length: true,
    }
}

/// A drawn job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Done {
    pub queue_job: u32,
    pub pages: u32,
    /// The page it was drawn on, and the grid.
    pub measured: Measured,
    pub metrics: Metrics,
}

/// Why [`print_job`] did not draw the job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobError {
    Draw(DrawError),
    /// The job cannot be drawn on the page the driver gave (`measured`, which the printer's
    /// state then shows, so the next such job is refused at acceptance).
    Plan {
        error: PlanError,
        measured: Measured,
    },
}

/// One job: measure, ask for a page as long as the job when it is longer than the driver's
/// page, plan, draw. Blocking.
pub fn print_job(
    drawer: &dyn Drawer,
    printer: &str,
    document: &str,
    layout: &Layout,
    grid: &Grid,
    font: Option<&str>,
    go_on: &dyn Fn() -> bool,
) -> Result<Done, JobError> {
    let first = drawer
        .measure(printer, None, font)
        .map_err(JobError::Draw)?;
    let as_long_as_needed = PageInfo {
        custom_length: true,
        ..first.page
    };
    let need = match plan(layout, &as_long_as_needed, grid) {
        Ok(p) => p.length,
        Err(error) => {
            return Err(JobError::Plan {
                error,
                measured: first,
            })
        }
    };
    let (wanted, measured, custom) = if need <= first.page.printable_h {
        (None, first, false)
    } else {
        let wanted = wanted_length(need, &first);
        let second = drawer
            .measure(printer, Some(wanted), font)
            .map_err(JobError::Draw)?;
        // What the driver gave, not what it was asked: its page holds the job, or the job goes
        // on its pages one after another.
        let granted = second.page.printable_h >= need;
        (Some(wanted), second, granted)
    };
    let page = PageInfo {
        custom_length: custom,
        ..measured.page
    };
    let drawing = match plan(layout, &page, grid) {
        Ok(p) => p,
        Err(error) => return Err(JobError::Plan { error, measured }),
    };
    let queue_job = drawer
        .draw(printer, document, wanted, &drawing, &measured.face, go_on)
        .map_err(JobError::Draw)?;
    Ok(Done {
        queue_job,
        pages: drawing.pages,
        measured,
        metrics: drawing.metrics,
    })
}

/// The printer's state of a measured page.
pub fn driver_page(m: &Measured, grid: &Metrics) -> DriverPage {
    let mm = px_to_mm(m.page.printable_w, m.page.dpi_x);
    DriverPage {
        printable_width_px: m.page.printable_w,
        printable_height_px: m.page.printable_h,
        printable_width_mm: (mm * 10.0).round() / 10.0,
        dpi_x: m.page.dpi_x,
        dpi_y: m.page.dpi_y,
        cell_width_px: grid.cell_w,
        cell_height_px: grid.cell_h,
        font: m.face.clone(),
        font_height_px: font_box(grid.cell_w, grid.cell_h).h,
    }
}

/// The text of a failed measure or drawing.
fn draw_failure(printer: &str, e: DrawError) -> DeviceError {
    match e {
        DrawError::Failed { step, error } => {
            let code = reason_for_draw_step(step);
            let part = if code == reason::DEVICE_WRITE {
                "; the document was not cancelled: what was drawn of it may still print"
            } else {
                ""
            };
            DeviceError::new(code, format!("Windows printer {printer:?}: {error}{part}"))
        }
        DrawError::Refused(why) => DeviceError::new(
            reason::DEVICE_CONNECT,
            format!("Windows printer {printer:?} is not printed to: {why}"),
        ),
        DrawError::Abandoned => DeviceError::new(
            reason::DEVICE_TIMEOUT,
            format!(
                "the job was not started in the Windows queue of {printer:?}: the service had \
                 stopped waiting"
            ),
        ),
    }
}

/// The last page a printer's driver gave, and the grid on it.
#[derive(Debug, Clone)]
struct Known {
    measured: Measured,
    metrics: Metrics,
    /// Whose page it is, for an `@default` entry (`None` for a printer the settings name).
    system_printer: Option<String>,
}

/// What a job (or a look) is drawn with: the grid and the font. A printer has its own, of its
/// settings; a job of a printer described in the request brings the one of that description, so
/// that two descriptions of one Windows printer share its queue and each is drawn its own way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pen {
    pub base: Base,
    pub grid: Grid,
    /// `None`: the first of [`FACES`] that exists.
    pub font: Option<String>,
}

impl Pen {
    pub fn new(settings: &DriverSettings, caps: &Capabilities) -> Pen {
        Pen {
            base: caps.base,
            grid: Grid {
                chars_per_line: caps.chars_per_line,
                margin_left: settings.margin_left,
                margin_right: settings.margin_right,
            },
            font: settings.font.clone(),
        }
    }
}

/// A Windows printer whose driver draws the page (method `windows_driver`).
pub struct WindowsDriver {
    settings: DriverSettings,
    /// The printer's own, for a job that brings none.
    pen: Pen,
    /// The printer's state and the `wait` follow-up: `windows_raw`'s, by the same spooler.
    queue: WindowsRaw,
    drawer: Arc<dyn Drawer>,
    write_timeout: Duration,
    sending: Arc<InFlight>,
    measuring: Arc<InFlight>,
    known: Arc<Mutex<Option<Known>>>,
}

impl WindowsDriver {
    pub fn new(
        settings: DriverSettings,
        caps: &Capabilities,
        spooler: Arc<dyn Spooler>,
        drawer: Arc<dyn Drawer>,
        write_timeout: Duration,
    ) -> WindowsDriver {
        WindowsDriver {
            queue: WindowsRaw::new(settings.printer.clone(), spooler, write_timeout),
            pen: Pen::new(&settings, caps),
            settings,
            drawer,
            write_timeout,
            sending: InFlight::new(1),
            measuring: InFlight::new(READS_IN_FLIGHT),
            known: Arc::new(Mutex::new(None)),
        }
    }

    fn remember(&self, measured: Measured, metrics: Metrics, system_printer: Option<String>) {
        *self.known.lock().expect("driver page") = Some(Known {
            measured,
            metrics,
            system_printer,
        });
    }

    async fn hand_over(
        &self,
        job_id: &str,
        layout: &Layout,
        pen: &Pen,
    ) -> Result<Handover, DeviceError> {
        let Some(token) = self.sending.enter() else {
            return Err(DeviceError::new(
                reason::DEVICE_TIMEOUT,
                format!(
                    "the Windows printer {:?} has not answered for an earlier job yet (its \
                     driver or print spooler hangs?); this job was not drawn",
                    self.settings.printer
                ),
            ));
        };
        let abandoned = Arc::new(AtomicBool::new(false));
        let chosen = Chosen::new(&self.settings.printer);
        let (spooler, which) = (self.queue.spooler(), chosen.clone());
        let (drawer, document, layout, grid, font, gave_up) = (
            self.drawer.clone(),
            job_id.to_string(),
            layout.clone(),
            pen.grid,
            pen.font.clone(),
            abandoned.clone(),
        );
        let call = move || -> Result<_, DeviceError> {
            let printer = which.name(&*spooler)?;
            Ok(print_job(
                &*drawer,
                &printer,
                &document,
                &layout,
                &grid,
                font.as_deref(),
                &|| !gave_up.load(Ordering::SeqCst),
            ))
        };
        let drawn = off_runtime(token, self.write_timeout, call).await;
        self.queue.remember(&chosen);
        let (printer, system_printer) = (chosen.shown(), chosen.system_printer());
        let result = match drawn {
            Ok(Err(no_printer)) => Err(no_printer),
            Ok(Ok(Ok(done))) => {
                self.remember(done.measured, done.metrics, system_printer.clone());
                Ok(Handover::Drawn {
                    job: QueueJob {
                        number: done.queue_job,
                        document: job_id.to_string(),
                        system_printer: system_printer.clone(),
                        fate: Fate::default(),
                    },
                    pages: done.pages,
                })
            }
            Ok(Ok(Err(JobError::Draw(e)))) => Err(draw_failure(&printer, e)),
            Ok(Ok(Err(JobError::Plan { error, measured }))) => {
                if let Ok(grid) = metrics(&measured.page, &pen.grid) {
                    self.remember(measured, grid, system_printer.clone());
                }
                Err(match error {
                    PlanError::Item(r) => {
                        DeviceError::new(r.code, format!("Windows printer {printer:?}: {}", r.text))
                    }
                    PlanError::Page(t) => DeviceError::new(
                        reason::DEVICE_CONNECT,
                        format!(
                            "Windows printer {printer:?}: its driver's page cannot hold the job: {t}"
                        ),
                    ),
                })
            }
            Err(Stopped::TimedOut) => {
                abandoned.store(true, Ordering::SeqCst);
                Err(DeviceError::new(
                    reason::DEVICE_TIMEOUT,
                    format!(
                        "the Windows printer {printer:?} did not take the job within {} ms; if its \
                         queue had begun taking it, it may still print it later (look at the \
                         Windows queue before printing again)",
                        self.write_timeout.as_millis()
                    ),
                ))
            }
            Err(Stopped::Panicked(e)) => Err(DeviceError::new(
                reason::DEVICE_WRITE,
                format!("drawing the job for the Windows printer {printer:?} failed: {e}"),
            )),
        };
        result.map_err(|e| e.of(system_printer))
    }

    /// The driver's page and font now, of the printer whose queue was looked at just before
    /// (`windows_raw`'s look): `@default` is asked once for the whole look.
    async fn measure_now(&self, chosen: Chosen, pen: &Pen) -> Result<DriverPage, DeviceError> {
        let printer = chosen.shown();
        let Some(token) = self.measuring.enter() else {
            return Err(DeviceError::new(
                reason::DEVICE_TIMEOUT,
                format!("earlier looks at the driver of {printer:?} have not been answered yet"),
            ));
        };
        let (drawer, name, font) = (self.drawer.clone(), printer.clone(), pen.font.clone());
        let measured = match off_runtime(token, self.write_timeout, move || {
            drawer.measure(&name, None, font.as_deref())
        })
        .await
        {
            Ok(Ok(m)) => m,
            Ok(Err(e)) => return Err(draw_failure(&printer, e)),
            Err(Stopped::TimedOut) => {
                return Err(DeviceError::new(
                    reason::DEVICE_TIMEOUT,
                    format!(
                        "the driver of {printer:?} did not tell its page within {} ms",
                        self.write_timeout.as_millis()
                    ),
                ))
            }
            Err(Stopped::Panicked(e)) => {
                return Err(DeviceError::new(
                    reason::DEVICE_CONNECT,
                    format!("asking the driver of {printer:?} for its page failed: {e}"),
                ))
            }
        };
        let grid = metrics(&measured.page, &pen.grid).map_err(|t| {
            DeviceError::new(
                reason::DEVICE_CONNECT,
                format!("Windows printer {printer:?}: its driver's page cannot hold the grid: {t}"),
            )
        })?;
        let page = driver_page(&measured, &grid);
        self.remember(measured, grid, chosen.system_printer());
        Ok(page)
    }
}

impl Device for WindowsDriver {
    fn print<'a>(
        &'a self,
        _job_id: &'a str,
        _bytes: &'a [u8],
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        Box::pin(async {
            Err(DeviceError::new(
                reason::DEVICE_CONNECT,
                "a windows_driver printer draws its jobs; it takes no printer commands",
            ))
        })
    }

    fn look<'a>(
        &'a self,
        pen: Option<&'a Pen>,
    ) -> DeviceFuture<'a, Result<Option<DriverPage>, DeviceError>> {
        Box::pin(async move { self.look_at_queue(pen).await.1 })
    }

    fn look_at_queue<'a>(&'a self, pen: Option<&'a Pen>) -> DeviceFuture<'a, LookedAtQueue> {
        Box::pin(async move {
            let (view, looked) = self.queue.look_now(self.write_timeout).await;
            let page = match looked {
                Ok(chosen) => self.measure_now(chosen, pen.unwrap_or(&self.pen)).await,
                Err(e) => Err(e),
            };
            (view, page.map(Some))
        })
    }

    fn queue_trouble(&self) -> DeviceFuture<'_, Option<(Status, String)>> {
        self.queue.queue_trouble()
    }

    fn busy(&self) -> bool {
        self.sending.busy() + self.measuring.busy() > 0 || self.queue.busy()
    }

    fn follow<'a>(
        &'a self,
        job: &'a QueueJob,
        wait: Duration,
    ) -> DeviceFuture<'a, (Outcome, Option<String>)> {
        self.queue.follow(job, wait)
    }

    fn watch<'a>(
        &'a self,
        job: &'a QueueJob,
        wait: Duration,
        stuck: StuckJob,
    ) -> DeviceFuture<'a, Watched> {
        self.queue.watch(job, wait, stuck)
    }

    fn draw<'a>(
        &'a self,
        job_id: &'a str,
        layout: &'a Layout,
        pen: Option<&'a Pen>,
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        Box::pin(self.hand_over(job_id, layout, pen.unwrap_or(&self.pen)))
    }

    /// The job's QR codes fit the page the driver last gave (or, before it was asked, the
    /// base's usual page): one that cannot is refused now (`bad_item`), not failed later. An
    /// `@default` printer is always held to the usual page only: the page known may be another
    /// printer's by the time the job prints.
    fn check(&self, layout: &Layout, pen: Option<&Pen>) -> Result<(), Refusal> {
        let pen = pen.unwrap_or(&self.pen);
        let page = match &*self.known.lock().expect("driver page") {
            Some(k) if self.settings.printer != DEFAULT_PRINTER => PageInfo {
                custom_length: true,
                ..k.measured.page
            },
            _ => nominal_page(pen.base),
        };
        match plan(layout, &page, &pen.grid) {
            Err(PlanError::Item(r)) => Err(r),
            // A page that cannot hold the grid is the printer's matter: told when it prints.
            Ok(_) | Err(PlanError::Page(_)) => Ok(()),
        }
    }

    /// The page last measured — when it is still this printer's: the page of what `@default` was
    /// before is not shown as the new default printer's.
    fn page(&self) -> Option<DriverPage> {
        let now = self.system_printer();
        self.known
            .lock()
            .expect("driver page")
            .as_ref()
            .filter(|k| k.system_printer == now)
            .map(|k| driver_page(&k.measured, &k.metrics))
    }

    fn system_printer(&self) -> Option<String> {
        self.queue.system_printer()
    }
}

/// The Ukrainian alphabet, capitals then small letters.
const UKRAINIAN_UPPER: &str = "АБВГҐДЕЄЖЗИІЇЙКЛМНОПРСТУФХЦЧШЩЬЮЯ";
const UKRAINIAN_LOWER: &str = "абвгґдеєжзиіїйклмнопрстуфхцчшщьюя";

/// The test sheet of a `windows_driver` printer: its name and settings, what its driver said of
/// its page (the printable width in millimetres and pixels, the resolution) and the grid and
/// font chosen on it — or why the driver could not be asked —, a ruler of the full width, every
/// Ukrainian letter, each text size, bold, a pair, a QR code, and a cut (the driver's: skipped).
pub fn test_sheet(
    name: &str,
    caps: &Capabilities,
    settings: &DriverSettings,
    page: Result<&DriverPage, &str>,
) -> Vec<Item> {
    let w = usize::from(caps.chars_per_line);
    let text = |t: String| Item::Text {
        text: t,
        align: Align::Left,
        bold: false,
        size: Size::Normal,
    };
    let rule = |c: &str| Item::Rule { ch: c.to_string() };
    let base = match caps.base {
        Base::Mm58 => "58mm",
        Base::Mm80 => "80mm",
    };
    let asked = settings.font.clone().unwrap_or_else(|| FACES.join(", "));
    let mut items = vec![
        Item::Text {
            text: "PRINT TEST".into(),
            align: Align::Center,
            bold: true,
            size: Size::Double,
        },
        Item::Text {
            text: name.to_string(),
            align: Align::Center,
            bold: false,
            size: Size::Normal,
        },
        rule("="),
        text("method: windows_driver".into()),
        text(format!("printer: {}", settings.printer)),
        text(format!("base: {base}")),
        text(format!("chars per line: {w}")),
    ];
    match page {
        Ok(p) => {
            items.push(text(format!(
                "printable width: {:.1} mm, {} px",
                p.printable_width_mm, p.printable_width_px
            )));
            items.push(text(format!(
                "page height: {} px; resolution {} x {} dpi",
                p.printable_height_px, p.dpi_x, p.dpi_y
            )));
            items.push(text(format!(
                "cell: {} x {} px",
                p.cell_width_px, p.cell_height_px
            )));
            items.push(text(format!("font: {}, {} px", p.font, p.font_height_px)));
        }
        Err(why) => items.push(text(format!("page: not measured ({why})"))),
    }
    items.push(text("font asked:".into()));
    items.push(text(asked));
    items.push(text(format!(
        "margins: left {:.1} mm, right {:.1} mm",
        f64::from(settings.margin_left) / 10.0,
        f64::from(settings.margin_right) / 10.0
    )));
    items.push(text("cut, drawer: by the driver's settings".into()));
    items.push(rule("-"));
    items.push(text("ruler:".into()));
    items.push(text(ruler_tens(w)));
    items.push(text(ruler_units(w)));
    items.push(rule("-"));
    items.push(text("Ukrainian:".into()));
    items.push(text(UKRAINIAN_UPPER.into()));
    items.push(text(UKRAINIAN_LOWER.into()));
    items.push(rule("-"));
    for (label, size) in [
        ("normal", Size::Normal),
        ("double height", Size::DoubleHeight),
        ("double width", Size::DoubleWidth),
        ("double", Size::Double),
    ] {
        items.push(Item::Text {
            text: label.into(),
            align: Align::Left,
            bold: false,
            size,
        });
    }
    items.push(Item::Text {
        text: "bold".into(),
        align: Align::Left,
        bold: true,
        size: Size::Normal,
    });
    items.push(Item::Pair {
        left: "pair: left".into(),
        right: "right 123.45".into(),
        bold: false,
    });
    items.push(Item::Qr {
        data: format!("print-service test: {name}"),
        size: None,
    });
    items.push(Item::Feed { lines: 3 });
    items.push(Item::Cut {});
    items
}
