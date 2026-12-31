//! # Version 2: the printer is described in the job
//!
//! In version 1 a printer is an entry of the service's settings and a request names it. In version
//! 2 there are no names: **every request carries the whole description of the printer** — how to
//! reach it ([`Connection`]) and what it can do ([`Profile`]). The service keeps no list of
//! printers and needs no settings file; the caller keeps the list. One print service may serve a
//! caller on another computer, and the two may be of different versions: this version is built for
//! that.
//!
//! What a job is — the items, the modes, the waits, the job ids, what `printed` means for each way
//! to reach a printer — is exactly what the crate's own docs say of version 1, and more kinds and
//! fields of items ("Items" below). Only what differs is here. Version 1 stays as it is, on its own
//! routes.
//!
//! ## Versioning: requests are strict, answers are open
//!
//! Every request and every answer carries `"schema_version": 2` ([`SCHEMA_VERSION`]); a request
//! with another value (or none) is refused `bad_schema_version`.
//!
//! * **Requests are strict.** An unknown field anywhere in a request — in the printer's
//!   description or in an item, too — is refused `bad_request`, and the text names the field: a
//!   field you send is either understood or reported, never ignored.
//! * **Answers are open.** A newer service may add fields to an answer. A caller **must ignore**
//!   the fields it does not know, and must be ready for a value it does not know — of `outcome`,
//!   of `state`, of the capabilities' `base`, `cut` and `qr` (the types here read it as
//!   `Unknown`). `reason_code` is a string; new codes may be added.
//!
//! ## Routes
//!
//! | route | what |
//! |---|---|
//! | `POST /v2/print` | a print job: body [`PrintRequest`], answer [`JobAnswer`] |
//! | `POST /v2/raw` | a job whose bytes the caller made itself ("A raw job" below): body [`RawRequest`], answer [`JobAnswer`] |
//! | `POST /v2/label` | a label on a label printer (the module [`label`]): body [`label::LabelRequest`], answer [`JobAnswer`] |
//! | `POST /v2/label/preview` | the commands a label printer would get, without printing: the same body, answer [`label::LabelPreview`] |
//! | `POST /v2/label/font` | a TrueType font into a label printer's memory, or out of it: body [`label::FontRequest`], answer [`JobAnswer`] |
//! | `POST /v2/label/font/preview` | the commands of that, without sending them: the same body, answer [`label::LabelPreview`] |
//! | `POST /v2/label/test` | a label that shows how a label printer is set up: body [`label::TestLabelRequest`], answer [`JobAnswer`] |
//! | `POST /v2/label/test/preview` | the commands of that, without printing: the same body, answer [`label::LabelPreview`] |
//! | `POST /v2/preview` | what a job would put on paper, without printing it: body [`PrintRequest`], answer [`Preview`] |
//! | `POST /v2/look` | a fresh look at a described printer: body [`LookRequest`], answer [`PrinterStatus`] |
//! | `POST /v2/test` | the test sheet on a described printer: body [`LookRequest`], answer [`JobAnswer`] |
//! | `GET /v2/about` | what this service is: [`About`] |
//! | `GET /v2/printers` | the printers the service's settings name, those of labels too: [`PrinterList`] |
//! | `GET /v2/system/printers?wait_ms=N` | the printers the operating system knows: [`SystemPrinterList`] |
//! | `GET /v2/system/serial?wait_ms=N` | the serial ports the operating system knows: [`SerialPortList`] |
//! | `GET /v2/system/usb?wait_ms=N` | the USB printers connected to the service's computer: [`UsbPrinterList`] |
//!
//! A body longer than 2 MB (2 097 152 bytes) is refused `bad_request`; that of the two routes of a font
//! may have 6 MB ([`label::MAX_FONT_BODY_BYTES`]).
//!
//! `/v2/preview`, the three `…/preview` routes of a label, `/v2/look` and the `/v2/system` routes answer an
//! error with [`ErrorAnswer`]; `/v2/print`, `/v2/raw`, `/v2/label`, `/v2/label/font`, `/v2/label/test` and
//! `/v2/test` answer a [`JobAnswer`] `refused`. The HTTP status mirrors the answer as in version
//! 1; the HTTP status of the new codes is below, with them.
//!
//! ## The printer
//!
//! `"printer": {"connection": {…}, "profile": {…}}` — both are required.
//!
//! ### `connection` — how to reach it, by its `kind`
//!
//! | kind | fields | what |
//! |---|---|---|
//! | `tcp` | `address` | a network ESC/POS printer, `host:port` (usually port 9100) |
//! | `windows_raw` | `printer` | a printer of the Windows print system, by its Windows name or `"@default"`: the service's ESC/POS bytes go through its queue as they are |
//! | `windows_driver` | `printer`, `font`?, `margin_left_mm`?, `margin_right_mm`? | a printer of the Windows print system whose Windows driver draws the page; the margins are 0 to 10 mm |
//! | `serial` | `port`, `baud`, `data_bits`?, `parity`?, `stop_bits`?, `flow`?, `hold`?, `open_timeout_ms`? | a printer on a serial port ([`Serial`]) |
//! | `usb` | `vendor_id`, `product_id`, `serial`?, `port_path`?, `hold`? | a USB printer reached directly, past the system's print queue ([`Usb`]) |
//! | `file` | `dir` | one file per job in a folder of the service's computer; for tests and diagnostics only |
//!
//! Not every service has every kind: [`About::connections`] says which ones it prints through. A
//! valid description of a kind this service does not have is refused
//! [`reason::CONNECTION_NOT_SUPPORTED`]. `file` is refused the same way unless the service was
//! started with the setting that allows it: a caller on the network must not be able to write
//! files.
//!
//! **A serial printer** gets the same ESC/POS bytes as a `tcp` one, and `printed` means that every
//! byte was taken by the port (on Linux: has left it). The whole job has the time the service gives
//! a device, and the time its bytes need at the port's speed; a printer that
//! does not take the data (it is off, or its flow control holds the line) ends the job
//! `device_timeout`, and what had not left is thrown away. `port` is what the service's own computer
//! calls it: `COM<number>` on Windows, a `/dev/…` path elsewhere; another form is refused
//! `bad_printer`. `hold` says who has the port between jobs: with `per_job` it is opened for the job
//! and closed after it; with `keep_open` the service keeps it, and no other program can have it,
//! until an error on it, until a `per_job` job, or until the printer is dropped as idle. Each job
//! brings its own settings and its own `hold`: the latest job's `hold` is what counts after it.
//!
//! **A look at a serial printer** is `ready` when the port opens, and [`PrinterStatus::state_text`]
//! says what that is worth: without flow control a printer cannot be told from an empty port. With
//! `rts_cts` or `dtr_dsr` a printer whose line (CTS, DSR) is low takes no data now: that is
//! `not_ready`. A port another program holds is `unknown`.
//!
//! **A USB printer** gets the same ESC/POS bytes, and `printed` means that the system's driver took
//! every one for it. (On Linux the last piece of a job, 8 KiB at most, may still fail on its way: the
//! system does not tell that, and it is `printed` too.) Nothing is installed for it: Windows and Linux
//! have the driver that lets a program write to a printer of the USB printer class, and only printers
//! that driver has can be reached (and are in `GET /v2/system/usb`).
//!
//! `vendor_id` and `product_id` say the model. Which one of that model it is, says `serial`, or
//! `port_path` for a printer that has no serial number; with both the serial number decides, and the
//! socket only among printers that share it. A `serial` is compared without regard to capitals. The
//! printer is looked for by this description at every open, so it is found again after it was pulled
//! out and plugged in (by `port_path`: in the same socket).
//!
//! - None is connected: the job ends `device_connect`.
//! - More than one fits: `usb_ambiguous`, and the text has the `port_path` of each. None is chosen
//!   for the caller.
//! - It is connected, but the system has not given it to its printer driver (another driver or
//!   program has it): `usb_interface_taken`.
//! - The system does not let it be opened: `usb_open_failed`, with the system's error number in the
//!   text. The same when the printer was pulled out, or another one took its place, while it was
//!   opened.
//! - This service has it open itself, under another description: `usb_described_twice`.
//!
//! Nothing was sent in any of these. `hold` means what it does for a serial port.
//!
//! ### `profile` — what it can do, over a base
//!
//! | field | values | default |
//! |---|---|---|
//! | `base` | `"58mm"`, `"80mm"` | required |
//! | `chars_per_line` | 16 to 128 | the base's: 32, 48 |
//! | `chars_per_line_condensed` | 16 to 128: the same in the printer's small font, for a `condensed` item | the base's: 42, 64 |
//! | `dots_per_line` | 200 to 1200: how many dots the printer prints across the paper | the base's: 384, 576 |
//! | `print_area_dots` | 200 to 1200, or 0: the width of the paper in dots, told to the printer at the beginning of each job ("The width of the paper" below); 0: it is not told | with `58mm` the profile's `dots_per_line` (384 when that is the base's too), 0 with `80mm` |
//! | `code_page` | `cp866`, `cp1125`, `cp1251` | `cp866` |
//! | `code_page_number` | the number the printer knows that code page by | the page's usual number |
//! | `cut` | `none`, `partial`, `full` | the base's: `none`, `partial` |
//! | `qr` | `native`, `raster`, `bit_image`, `none`: who draws a QR code ("Pictures" below) | `native` |
//! | `qr_size` | 1 to 16: the module size, in dots, of a `qr` item that gives none | the base's: 5, 6 |
//! | `barcode` | `native`, `raster`, `none`: who draws a `barcode` item ("Pictures" below) | `native` |
//! | `drawer` | `true`, `false` | `false` |
//! | `beep` | `none`, `bel` (the character BEL), `esc_b` (`ESC B`, two beeps): how the printer beeps for a job with `beep` | `none` |
//! | `density_command` | `none`, `gs_paren_k` (`GS ( K`, function 49), `dc2_hash` (`DC2 #`): how the printer is told how dark to print | `none` |
//! | `density` | with `gs_paren_k`: -6 to 8, 0 is the printer's usual one, below it lighter; with `dc2_hash`: 0 to 255, the command's own number | none: required with a `density_command`, refused without one |
//! | `max_text_scale` | 1 to 8: the most times its letters can be enlarged, for the `width` and `height` of a `text` item | 8 |
//! | `image` | `picture`, `none`: whether it prints an `image` item | `picture` |
//! | `stored_logo` | `none`, `fs_p` (`FS p`), `gs_paren_l` (`GS ( L`, function 69): how the printer is told to print a logo kept in its own memory | `none` |
//! | `feed_before` | 0 to 255 lines fed before the job's first item | 0 |
//! | `feed_after` | 0 to 255 lines fed after the job's last item | 0 |
//! | `cut_after` | `true`: a cut after `feed_after` | `false` |
//! | `unencodable` | `substitute`, `refuse`, `draw`: what to do with a character the code page lacks | `substitute` |
//! | `text` | `printer`, `service`: who draws the letters ("The letters the service draws" below) | `printer` |
//! | `text_font`, `text_font_bold` | the fonts the service draws them with: the names of `GET /v2/printers`, monospaced ones | `mono`, `mono-bold` |
//! | `status` | `none`, `dle_eot` (`DLE EOT` 1 to 4): how the printer is asked whether it is ready ("Is the printer ready" below) | `none` |
//! | `check_before_print` | `true`: a job is sent only when the printer is not known to be out of order | `false` |
//! | `queue_stuck_job` | `leave`, `cancel`: what becomes of a job that stays in a Windows queue ("A job in a Windows queue" below) | `leave` |
//!
//! `feed_before`, `feed_after` and `cut_after` are **added** to the job's own `feed` and `cut`
//! items, never instead of them. With `"cut": "none"` a `cut_after` is skipped and reported in
//! `skipped` like a `cut` item, with `index` = the number of the job's items.
//!
//! The density is sent once, at the beginning of each job. No field here takes bytes to be sent
//! as they are: that is what a raw job is for ("A raw job" below).
//!
//! **The width of the paper.** A printer puts a centred line, and one at the right edge, by the width
//! it takes the paper to have: a printer of 80 mm with a tape of 58 mm in it prints them past the
//! edge. `print_area_dots` tells it the width (`GS W`), right after the `ESC @` a job of items begins
//! with. A profile of `58mm` need not give it: the printer is told the width the service draws in,
//! `dots_per_line`. The key changes nothing in how the service lays a job out, and a printer cuts or
//! wraps what is wider than its print area: with more `chars_per_line` than fit in 384 dots a profile
//! of `58mm` gives its true `dots_per_line` too. 0 is for a printer that misbehaves on the command.
//!
//! For `windows_driver` the driver draws every letter and cuts and opens a drawer by its own
//! settings: `code_page`, `code_page_number`, `dots_per_line`, `print_area_dots`, `cut`, `qr`,
//! `qr_size`, `barcode`, `drawer`, `beep`, `density_command`, `density`, `cut_after`, `text`,
//! `text_font`, `text_font_bold` and `draw` of `unencodable` are refused (`bad_printer`); the others
//! apply. A `condensed` item is drawn in the same font, narrower: as high
//! as the others, and `chars_per_line_condensed` characters to the line. `stored_logo` is taken and
//! does nothing, there and for `file`: neither has such a memory, and a `logo` item is skipped.
//! `status` is taken and does nothing for `windows_raw`, `windows_driver` and `file`: such a printer
//! cannot be asked. Of the first two `check_before_print` asks the Windows queue; for `file` it does
//! nothing. `queue_stuck_job` does nothing but for a Windows queue.
//!
//! A description that is not valid is refused `bad_printer`, and the text names the field.
//!
//! ## Items
//!
//! Those of version 1, and:
//!
//! | kind | fields | what it prints |
//! |---|---|---|
//! | `text`, `pair` | `condensed` (default `false`) | the same in the printer's small font (font B), wrapped to `chars_per_line_condensed` |
//! | `text` | `width`, `height` | 1 to 8 each: the letters that many times as wide and as high (the one left out is 1). The line is wrapped to `chars_per_line` divided by `width`. Not together with `size` |
//! | `text` | `underline`, `inverse` (default `false`) | underlined; white on black. With both the letters are white on black, without a line |
//! | `table` | `columns`, `rows`, `condensed` | "Tables" below |
//! | `image` | `data`, `align`, `width_dots` | "Images" below |
//! | `logo` | `number` (1 to 255, default 1) | the logo of this number from the printer's own memory, centred. A printer whose profile has no `stored_logo` prints the job without it, and the answer says `logo_skipped`. Nothing here writes a logo into the printer |
//! | `barcode` | `data`, `height`, `text` | a Code 128 bar code, centred. `data`: 1 to 48 characters of ASCII, space to `~`. `height`: 16 to 255 dots, default 80. `text`: `below` (default) prints the data under the bars, `none` does not |
//!
//! A `barcode`, `table`, `image` or `logo` item with anything wrong in it, and a `text` item whose
//! `width` or `height` is wrong or stands beside a `size`, is refused `bad_request`, and the text
//! names the field.
//!
//! Letters larger than the profile's `max_text_scale` are printed at that scale, and the answer says
//! `text_scale_lowered`. The four sizes of `size` are not limited by it.
//!
//! ### Tables
//!
//! ```json
//! {"kind": "table",
//!  "columns": [{"share": 3}, {"share": 1, "align": "right"}],
//!  "rows": [[{"text": "Coffee", "bold": true}, {"text": "1 234.00", "nowrap": true}]]}
//! ```
//!
//! There are 1 to 8 columns, with one space between them; all of them have a `width` or all of them
//! a `share`. `width` is a column's width in characters; `share` is its part of the line: what the
//! spaces leave of `chars_per_line` is divided by the shares, exactly. Columns that are wider than
//! the line together, or a share that leaves a column no character, are refused.
//!
//! Every row has a cell for every column. A cell is wrapped inside its column (`"\n"` starts a new
//! line, as in a `text`), and the row is as high as its highest cell. A cell with `"nowrap": true` is
//! never broken: when it is wider than its column, the row's `nowrap` cells go under the row, at the
//! right edge — as the right part of a `pair` does that leaves no room for the left one. Only a cell
//! longer than the whole line is still wrapped to it.
//!
//! ### Images
//!
//! `data` is a PNG file in base64, 256 KiB of it at most: black and white, grey or colour, of at most
//! 8 000 000 dots. A dot darker than half is black, a transparent one is white. An image wider than
//! `width_dots` (default: `dots_per_line`; more than that is taken as that) is made smaller by a
//! whole number of times, never larger; what is left may be 4096 dots high. It is sent as a QR code
//! the service draws is: the way the profile's `qr` names, by `GS v 0` when that is `native` or
//! `none`. A PNG that cannot be read is refused `bad_request`, and nothing is printed. A printer with
//! `"image": "none"` prints the job without it, and the answer says `image_skipped`.
//!
//! A job may carry `"beep": true` ([`PrintRequest::beep`]): the printer beeps after the last item
//! that prints something, before what is fed and cut after it. A printer without a beep in its
//! profile prints the job all the same, and the answer says `beep_unsupported`.
//!
//! ### Pictures: a QR code and a bar code the service draws itself
//!
//! With `"qr": "native"` the printer draws the code from its data, at the size asked. Many cheap
//! printers cannot: with `raster` the service draws the same code and sends it as a picture
//! (`GS v 0`), with `bit_image` as the older column picture (`ESC *`, 24 dots a line), for a printer
//! that has no `GS v 0`. The picture is centred on `dots_per_line`, with 4 modules of blank paper on
//! each side, and is sent in bands of at most 48 dot rows.
//!
//! It is always printed. A code wider than the paper at the size asked is drawn smaller, down to 2
//! dots a module (a size of 1 is drawn at 2 too); the answer says the size
//! ([`JobAnswer::qr_size_used`]). One that does not fit at 2 is not drawn: its data is printed as
//! text in its place, and the answer says so ([`JobAnswer::qr_as_text`]). In that text a character
//! the printer lacks is always replaced, with `"unencodable": "refuse"` too, and a control
//! character other than `"\n"` is `?`.
//!
//! A bar code is drawn by the printer (`native`: `GS k`) or by the service (`raster`: the picture
//! goes the way `qr` names, by `GS v 0` when `qr` is `native` or `none`). Its bars are 2 dots a
//! module, 1 when that is too wide for the paper (10 modules of blank paper on each side counted).
//! One that is still too wide, and every one with `"barcode": "none"`, is printed as text, and the
//! answer says so ([`JobAnswer::barcode_as_text`]).
//!
//! For `windows_driver` the service draws both on the driver's page. A QR code is made smaller until
//! it fits, and refused `bad_item` when it does not fit at all, as in version 1. A bar code that is
//! wider than the page the driver turns out to have is printed as text.
//!
//! ## A raw job
//!
//! `POST /v2/raw` is for a program that makes the printer's bytes itself: its own ESC/POS, or
//! another language (a label printer's). It gives the printer's `connection` and no profile — there is
//! nothing to lay out — and the bytes in `data`, base64 of the standard alphabet with its padding:
//! 1 to 1 048 576 bytes ([`MAX_RAW_BYTES`]).
//!
//! The service does not look at the bytes and changes none: no code page, no replaced character, no
//! check of control characters, and nothing before or after them — no initialising, no feed, no
//! cut. What they do to the printer (a code page chosen, letters left bold) stays there for the job
//! that follows; a job of items begins with `ESC @` and sets what it needs. The other way round too:
//! a job of items leaves its code page and its print area in the printer, so a raw job that needs its
//! own state begins with its own `ESC @`.
//!
//! Everything else is as with `/v2/print`: the printer's queue is the same one, so raw jobs and jobs
//! of items print in the order they were accepted; the modes, the waits, the outcomes and the `job_id`
//! are the same (a repeat: the same id and the same bytes).
//!
//! A `windows_driver` connection is refused [`reason::RAW_NEEDS_A_BYTE_CONNECTION`]: a driver draws
//! pages. A service whose settings leave raw jobs out refuses them all, [`reason::RAW_DISABLED`], and
//! has no [`feature::RAW`].
//!
//! ## Is the printer ready
//!
//! A look says it in [`PrinterStatus::status`]: `{"ready": "no", "reasons": ["paper_out"], "source":
//! "printer_answer"}`. `ready` is `unknown` whenever it is not known: the service does not guess.
//!
//! What is asked, in this order; the first that says `no` is the answer (but see `usb`):
//!
//! | connection | asked | |
//! |---|---|---|
//! | `tcp`, `serial` | is the connection made | not made: `no`, `not_connected`, by `port_signal`. Made: that alone is `unknown`, a printer without paper connects too. A serial port another program holds is `unknown` |
//! | `serial` | the line its `flow` obeys: CTS with `rts_cts`, DSR with `dtr_dsr` | low: `no`, `offline`, by `port_signal`. Up: it takes data, `unknown`. With `none` and `xon_xoff`, and on a Bluetooth port, the lines are not looked at |
//! | `usb` | is it connected | not: `no`, `not_connected`, by `port_signal`. One that another program holds, or that cannot be opened, is `unknown` |
//! | `usb` | its port status, a byte of the USB printer class | no paper, not selected, an error: `no`, `paper_out`, `offline`, `error`, by `usb_port_status`. None of these: `yes`, by the same — some printers always say so, whatever is the matter with them |
//! | `tcp`, `serial`, `usb` | the printer itself, when the profile's `status` is `dle_eot` | its answers: `yes` or `no`, by `printer_answer`; a USB printer's count instead of its port status. An answer that does not come within 500 ms, or is no answer to that question: `unknown`, `no_answer` (`no` if an earlier one of the four, or the port status, had said so) |
//! | `windows_raw`, `windows_driver` | the Windows queue: its flags, [`PrinterStatus::windows_queue`] | one that stops the paper: `no`, by `windows_queue`, with `queue_paused`, `queue_offline`, `queue_paper_out`, `queue_paper_jam`, `queue_door_open`, `queue_user_intervention`, `queue_error`. None: `unknown`, by the same, never `yes`: many drivers report nothing at all |
//! | `file` | nothing | `unknown`, by `none` |
//!
//! `paper_low` is said of a printer that is ready: it still prints.
//!
//! With `"check_before_print": true` a job's printer is asked the same just before the job, on the
//! connection the job then goes by. `no`: the job ends [`Outcome::NotReady`] with this in
//! [`JobAnswer::status`], and not one byte of it is sent. The service forgets its `job_id` then: the
//! same job asked for again is tried again. `yes` and `unknown`: it is printed. In `queue` mode the
//! caller is answered before that is known, so ask for such a job in `wait` mode.
//!
//! The printer is never asked in the middle of a job: a look waits until the job in hand has gone,
//! and is `unknown` when its own time is out before that.
//!
//! ## A job in a Windows queue
//!
//! Handed to a Windows queue (`windows_raw`, `windows_driver`) a job is not on paper yet. In `wait` mode
//! the service watches it there, by its number, until the wait runs out, and the answer says in
//! [`JobAnswer::queue`] what was seen:
//!
//! | `queue` | outcome | |
//! |---|---|---|
//! | `delivered` | `printed` | it has left the queue, or the queue marks it printed: the printer was given all of it |
//! | `waiting` | `accepted_not_finished` | the wait ran out, and it is still there |
//! | `stuck` | `failed`, with `queue_paper_out`, `queue_user_intervention`, `queue_offline` or `queue_error` | the queue showed that it cannot be printed, for about a second without a break: `reason_text` says how long. **The queue holds it: it may print when the printer is put right** |
//! | `cancelled` | `failed`, with the same or, when only the wait ran out, `queue_job_cancelled` | `"queue_stuck_job": "cancel"`: the service deleted it from the queue. What the printer had taken of it may be on paper |
//! | `deleted` | `accepted_not_finished` | somebody else deleted it there; whether it was printed is not known |
//!
//! With `cancel` a job that would be `stuck` or `waiting` is deleted: the service's own job, by its
//! number and its name, never another program's. When Windows does not let it, the answer is the one
//! of `leave` and says so. Only a job somebody waits for is watched: one asked for in `queue` mode, and
//! one that reaches the Windows queue when the wait is over already, stay there as with `leave`.
//!
//! The same `job_id` asked for again is never handed over a second time: it is watched again, and one
//! that was cancelled is answered `failed` again. To print it after all takes a new `job_id`. A raw job
//! has no profile, and is left in the queue. Version 1 answers as it always did.
//!
//! ## Preview
//!
//! `POST /v2/preview` takes the body of a print and answers what would be on paper, line by line
//! ([`Preview`]): the texts as they are laid out, wrapped and with the replaced characters in them, a
//! place for each QR code and bar code, `[image 120x80]` for an image of 120 by 80 dots, `[logo 1]` for
//! a logo, an empty line for each line fed. Nothing is queued, no
//! `job_id` is remembered, and the printer is not asked anything: a description of a connection this
//! service does not have is previewed too. What a print would refuse because of the job or the
//! profile, a preview refuses, by the same reason.
//!
//! ### A character the code page lacks
//!
//! A receipt that was issued must reach the paper, so with `"unencodable": "substitute"` (the
//! default) such a character is replaced and the job is printed. A character the page has is always
//! printed as it is. Else the first of these is printed that the page has whole, and `?` when there
//! is none:
//!
//! | character | printed |
//! |---|---|
//! | `і` `І` `ї` `Ї` `є` `Є` | Latin `i` `I` `i` `I` `e` `E` |
//! | `ґ` `Ґ` | `г` `Г` |
//! | `«` `»` `„` `“` `”` | `"` |
//! | `‘` `’` `ʼ` | `'` |
//! | `–` `—`, the no-break hyphen (U+2011), the minus sign (U+2212) | `-` |
//! | `…` | `...` |
//! | `×` | `x` |
//! | the no-break space, the narrow one (U+202F), the thin space (U+2009) | a space |
//! | `№` | `N` |
//! | `€` | `EUR` |
//! | `₴` | `грн`, or `UAH` |
//!
//! The width of a line is counted with what is printed. The answer says what was replaced
//! ([`JobAnswer::substituted`]), so that the caller can tell a person which code page to choose. The
//! data of a `qr` item is not text and is never changed (unless it is printed as text). A `rule` whose character has a longer
//! stand-in is filled with it.
//!
//! With `"refuse"` the job is refused `char_not_in_code_page`, as in version 1. With `"draw"` the
//! service draws the line that has such a character (the next section), and only what its font lacks
//! too is replaced. **A control character is refused in all of them** (only `"\n"` in a `text` is
//! allowed). For `windows_driver` the
//! character that cannot be printed is one beyond U+FFFF (an emoji), and it is `?`.
//!
//! The test sheet (`POST /v2/test`) has a line with the whole Ukrainian alphabet and
//! the money, quote and dash characters, and is always printed with `substitute`. After it the same few
//! words are printed in each of the three code pages by its usual number, each line named: the one a
//! person can read says which `code_page` the printer has (not on a sheet a Windows driver draws). The
//! last of these lines is drawn by the service, unless the profile says `"image": "none"`.
//!
//! ### The letters the service draws
//!
//! For a printer whose own font has not the letters of a receipt. The service lays the job out as it
//! always does and sends a line of text as a picture, the way an image goes:
//!
//! - `"unencodable": "draw"`: the lines with a character the code page lacks, each of them whole. All the
//!   others are the printer's own text.
//! - `"text": "service"`: every line of text, `rule` items and the letters under a bar code the service
//!   draws too. The code page counts for nothing then, nor does `unencodable`: a character the font
//!   lacks is replaced whatever it says.
//!
//! The letters stand on the same grid the printer's own would: one is `dots_per_line` divided by
//! `chars_per_line` dots wide (by `chars_per_line_condensed` in a `condensed` item), whole dots, and a line
//! is 24 dots high, a condensed one too. `bold`, `size`, `width`, `height`, `underline`, `inverse` and
//! `align` are drawn as well. A picture is much more data than text: about 1.2 KB a line on 58 mm paper.
//!
//! The fonts are DejaVu Sans Mono, or a file of the service's fonts folder. One whose letters are of
//! different widths is refused `bad_printer`, and so are both ways of drawing with `"image": "none"`. A
//! character the fonts lack is replaced as one the code page lacks is, and is in
//! [`JobAnswer::substituted`].
//!
//! ## One queue per physical printer
//!
//! The service makes a printer's queue at the first request that describes it (a look and a test
//! sheet too). Which printer it is, the **connection** says, not the profile. The printer's key,
//! as [`PrinterStatus::name`] shows it:
//!
//! | connection | key |
//! |---|---|
//! | `tcp` | `tcp:<host>:<port>`: an IP address in its usual form, a host name in lower case without a dot at its end |
//! | `windows_raw`, `windows_driver` | `windows_raw:<name in lower case>`, `windows_driver:<name in lower case>` (`@default` is a key of its own) |
//! | `serial` | `serial:<port>`: `COM3` in capitals on Windows; elsewhere the path the given one leads to (`/dev/serial/by-id/…` and `/dev/ttyUSB0` are one key), or as it was given when there is no such device now |
//! | `usb` | `usb:<vendor>:<product>`, four hexadecimal digits each, then `:"<serial>"` and `@"<port_path>"`, those that are given, in capitals and in quotes: `usb:04b8:0202:"J2"` |
//! | `file` | `file:<dir>`, without a slash at its end |
//!
//! So two callers that describe one address share one queue, and their jobs print one after
//! another, each laid out by the profile **it** came with (for `windows_driver` also its own font
//! and margins). Version 1 is one of those callers: a printer the settings name, or a version 1
//! request described, is the same queue when its key is the same.
//!
//! A host name is not resolved to find the key: **a host name and its IP address are two keys**, so
//! two queues — the service then may connect to the printer twice at once. So are a USB printer's
//! two numbers alone, its serial number and its socket: there only one of the queues can have the
//! printer at a time, and a job of the other one ends `usb_described_twice` when it is not given back
//! in time (with `keep_open` it is not). **One printer, one description**, `hold` aside.
//!
//! What names a printer has a longest length, in characters: the host of an address 253, a Windows
//! printer's name 260, a `dir` 1024, a serial `port` and the `serial` and `port_path` of a USB printer
//! 255. A longer one is refused `bad_printer`.
//!
//! A printer that has been idle for a while (nothing queued, nothing in hand; the service's
//! `idle_printer_secs`, 600 s by default) is dropped, and the next request makes it anew. The job
//! ids are not dropped with it: the service remembers the last 2000 of the printers that requests
//! describe, all of them together, until it is restarted. A `job_id` protects against a network
//! retry, not against a repeat the next day. A repeat is judged by the id and by what is to be
//! printed: the same id with something else is another job, which is printed, and the answer says so
//! ([`JobAnswer::job_id_reused`]); a deliberate reprint needs a new id. (The `print_area_dots` a job
//! of items told the printer is not looked at: the receipt is the same.) (Version 1 judges by the id
//! alone. The ids are shared, and the version of the later request decides.)
//!
//! At most `max_described_printers` (64 by default) are kept at once; a request that would make one
//! more takes the place of the one that has been idle longest (dropped before its time then), and
//! is refused [`reason::TOO_MANY_PRINTERS`] when every one of them is busy. A printer the settings
//! name is never dropped.
//!
//! ## Reason codes
//!
//! Those of version 1 (with the meaning they have there) without `inline_printer_off`, and these; all of
//! them are in [`reason::ALL`]. `unknown_printer` is only of a label printer's name (404): no other request
//! names a printer.
//!
//! | code | outcome | HTTP | meaning |
//! |---|---|---|---|
//! | `described_printer_off` | refused | 403 | the service's settings leave it only the printers they name (version 1, and the label printers): no request may describe one ([`About::described_printers`]) |
//! | `connection_not_supported` | refused | 400 | the description is valid, but this service has no such connection (or does not allow it: `file`) |
//! | `raw_disabled` | refused | 403 | the service's settings leave raw jobs out ("A raw job"), and with them the font of a label printer |
//! | `raw_needs_a_byte_connection` | refused | 400 | a raw job or a label for a `windows_driver` connection |
//! | `connection_too_slow` | refused | 400 | a font for a label printer on a `serial` connection: at the port's speed it needs more time than the service gives a font. Nothing was sent; the text has both times |
//! | `too_many_printers` | refused | 503 | the service keeps as many described printers as it may, and every one of them is busy; try again later |
//! | `device_busy` | failed | 502 | another program holds the serial port or the USB printer, and did not give it back within the time a device has; nothing was sent |
//! | `usb_ambiguous` | failed | 502 | more than one connected USB printer fits the description; nothing was sent |
//! | `usb_interface_taken` | failed | 502 | the USB printer is connected, but the system has not given it to its printer driver; nothing was sent |
//! | `usb_open_failed` | failed | 502 | the system did not let the USB printer be opened, or the printer changed while it was opened; nothing was sent |
//! | `usb_described_twice` | failed | 502 | this service itself has the USB printer open, for requests that describe it in another way ("One queue per physical printer"), and did not give it back within the time a device has; nothing was sent |
//! | `queue_paper_out`, `queue_user_intervention`, `queue_offline`, `queue_error` | failed | 502 | the Windows queue holds the job and shows this of it ("A job in a Windows queue"); it may still print |
//! | `queue_job_cancelled` | failed | 502 | the wait ran out, and the service deleted the job from the Windows queue |
//!
//! The outcome `not_ready` has no reason code, its `status` says why; its HTTP status is 503.
//!
//! While the service stops, every request is refused `stopping` (503). A request accepted at the
//! very moment the stop began may be answered `queued` (or `accepted_not_finished`) and its job
//! dropped with the queue — in version 1 it is so too: a queue lives in memory and does not outlive
//! the service.
//!
//! ## Who may call
//!
//! Any program that can reach the port: the service asks nobody who they are. By default it listens
//! on its own computer only.
//!
//! **A web page** (a trading program that runs in a browser) is served only if the service's owner
//! listed its origin, `scheme://host[:port]`; by default none is: otherwise any page somebody opens
//! could print through their computer. [`About::browser_origins`] says how many are listed. A page
//! sends its requests as a program does; the browser adds the headers. On every route, before
//! anything else of the request is read:
//!
//! - an `Origin` that is listed: the request is served, and the answer (a refusal too) has
//!   `Access-Control-Allow-Origin: <that origin>` and `Vary: Origin`. No cookies and no other
//!   credentials are allowed;
//! - an `Origin` that is not listed (`null` is none): refused `browser_request` (403), without those
//!   headers, so the page is not shown the answer — its browser says so in its console;
//! - `OPTIONS`, a browser's question before a page's request: 204 for a listed origin, with the
//!   methods `GET, POST`, the header `Content-Type`, and
//!   `Access-Control-Allow-Private-Network: true` when that is asked; 403 for any other, or without
//!   an `Origin`;
//! - no `Origin` but a `Sec-Fetch-Site`: served when it is `none` (an address typed into the browser)
//!   or `same-origin`, else refused `browser_request`.
//!
//! The `Content-Type` of a `POST` must be `application/json` (parameters, `charset`, are allowed);
//! any other, or none, is refused `bad_request`. (Version 1 refuses the types a form can send,
//! `browser_request`: an old browser sends a form of another site without an `Origin`.)
//!
//! A page opened from a file has the origin `null`, which no list can name: only `*` allows it. Serve
//! such a page from an address.
//!
//! ## Example
//!
//! ```json
//! POST /v2/print
//! {
//!   "schema_version": 2,
//!   "printer": {
//!     "connection": {"kind": "tcp", "address": "192.0.2.10:9100"},
//!     "profile": {"base": "80mm", "code_page": "cp1251", "feed_after": 3, "cut_after": true}
//!   },
//!   "mode": "wait",
//!   "wait_ms": 3000,
//!   "job_id": "order-1042",
//!   "items": [
//!     {"kind": "text", "text": "SHOP", "align": "center", "bold": true, "size": "double"},
//!     {"kind": "pair", "left": "Bread", "right": "25.00"}
//!   ]
//! }
//!
//! 200 {"schema_version": 2, "outcome": "printed", "job_id": "order-1042"}
//! ```

use serde::{Deserialize, Serialize};

pub mod label;

use self::label::TextRender;
pub use crate::{Align, Base, Cut, Mode, Size, MAX_JOB_ID_CHARS};

/// The schema version of every request and answer of this module.
pub const SCHEMA_VERSION: u32 = 2;

/// The stable reason codes of version 2.
pub mod reason {
    pub use crate::reason::{
        ADDRESS_NOT_ALLOWED, BAD_ITEM, BAD_PRINTER, BAD_REQUEST, BAD_SCHEMA_VERSION,
        BROWSER_REQUEST, CHAR_NOT_IN_CODE_PAGE, DEVICE_CONNECT, DEVICE_TIMEOUT, DEVICE_WRITE,
        QR_NOT_SUPPORTED, QUEUE_BYTES_FULL, QUEUE_FULL, STOPPING, UNKNOWN_ITEM, UNKNOWN_PRINTER,
    };

    /// The described connection is valid, but this service does not print through it.
    pub const CONNECTION_NOT_SUPPORTED: &str = "connection_not_supported";
    /// The service keeps as many described printers as it may.
    pub const TOO_MANY_PRINTERS: &str = "too_many_printers";
    /// The service's settings do not let a request describe a printer.
    pub const DESCRIBED_PRINTER_OFF: &str = "described_printer_off";
    /// The service's settings do not allow raw jobs.
    pub const RAW_DISABLED: &str = "raw_disabled";
    /// A raw job or a label for a printer that takes no bytes: its driver draws pages.
    pub const RAW_NEEDS_A_BYTE_CONNECTION: &str = "raw_needs_a_byte_connection";
    /// A font that the serial port, at its speed, cannot take in the time a font has.
    pub const CONNECTION_TOO_SLOW: &str = "connection_too_slow";
    /// Another program holds the serial port or the USB printer.
    pub const DEVICE_BUSY: &str = "device_busy";
    /// More than one connected USB printer fits the description.
    pub const USB_AMBIGUOUS: &str = "usb_ambiguous";
    /// The USB printer is connected, and the system's printer driver does not have it.
    pub const USB_INTERFACE_TAKEN: &str = "usb_interface_taken";
    /// The USB printer could not be opened.
    pub const USB_OPEN_FAILED: &str = "usb_open_failed";
    /// This service has the USB printer open itself, for requests that describe it in another way.
    pub const USB_DESCRIBED_TWICE: &str = "usb_described_twice";
    /// The Windows queue holds the job, and the printer has no paper.
    pub const QUEUE_PAPER_OUT: &str = "queue_paper_out";
    /// The Windows queue holds the job, and the printer needs a person.
    pub const QUEUE_USER_INTERVENTION: &str = "queue_user_intervention";
    /// The Windows queue holds the job, and the printer is offline.
    pub const QUEUE_OFFLINE: &str = "queue_offline";
    /// The Windows queue holds the job, and shows an error or that it is blocked.
    pub const QUEUE_ERROR: &str = "queue_error";
    /// The service deleted the job from the Windows queue when the wait ran out.
    pub const QUEUE_JOB_CANCELLED: &str = "queue_job_cancelled";

    /// Every reason code of version 2.
    pub const ALL: &[&str] = &[
        BAD_REQUEST,
        BAD_SCHEMA_VERSION,
        BAD_PRINTER,
        UNKNOWN_PRINTER,
        DESCRIBED_PRINTER_OFF,
        CONNECTION_NOT_SUPPORTED,
        RAW_DISABLED,
        RAW_NEEDS_A_BYTE_CONNECTION,
        CONNECTION_TOO_SLOW,
        TOO_MANY_PRINTERS,
        UNKNOWN_ITEM,
        BAD_ITEM,
        CHAR_NOT_IN_CODE_PAGE,
        QR_NOT_SUPPORTED,
        QUEUE_FULL,
        QUEUE_BYTES_FULL,
        STOPPING,
        BROWSER_REQUEST,
        DEVICE_CONNECT,
        ADDRESS_NOT_ALLOWED,
        DEVICE_BUSY,
        USB_AMBIGUOUS,
        USB_INTERFACE_TAKEN,
        USB_OPEN_FAILED,
        USB_DESCRIBED_TWICE,
        DEVICE_WRITE,
        DEVICE_TIMEOUT,
        QUEUE_PAPER_OUT,
        QUEUE_USER_INTERVENTION,
        QUEUE_OFFLINE,
        QUEUE_ERROR,
        QUEUE_JOB_CANCELLED,
    ];
}

// ── requests: strict ─────────────────────────────────────────────────────────

/// `POST /v2/print`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrintRequest {
    pub schema_version: u32,
    pub printer: Printer,
    pub mode: Mode,
    /// `wait` mode only: how long to wait, in milliseconds (clamped to the service's maximum).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
    /// Against a network retry (see the crate docs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// Beep once the job is printed, the way the profile says ([`Profile::beep`]).
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub beep: bool,
    pub items: Vec<Item>,
}

/// The most bytes of a raw job.
pub const MAX_RAW_BYTES: usize = 1024 * 1024;

/// `POST /v2/raw`: a job in the printer's own bytes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawRequest {
    pub schema_version: u32,
    /// As in a printer's description; any but `windows_driver`.
    pub connection: Connection,
    pub mode: Mode,
    /// As [`PrintRequest::wait_ms`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
    /// As [`PrintRequest::job_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// The bytes in base64 (the standard alphabet, with padding): 1 to [`MAX_RAW_BYTES`] of them.
    pub data: String,
}

/// The item kinds of version 2 (the `kind` of an [`Item`]).
pub const ITEM_KINDS: &[&str] = &[
    "text", "pair", "rule", "table", "qr", "barcode", "image", "logo", "feed", "cut", "drawer",
];

/// What the `width` and the `height` of a `text` may be, and [`Profile::max_text_scale`].
pub const TEXT_SCALES: std::ops::RangeInclusive<u8> = 1..=8;

/// How many columns a `table` may have.
pub const TABLE_COLUMNS: std::ops::RangeInclusive<usize> = 1..=8;

/// The longest `data` of an `image`, in characters of base64.
pub const MAX_IMAGE_DATA: usize = 256 * 1024;

/// The most dots of an `image`'s PNG, its width times its height.
pub const MAX_IMAGE_DOTS: u64 = 8_000_000;

/// The most rows of dots of an `image` on paper.
pub const MAX_IMAGE_ROWS: u32 = 4096;

/// How many characters the data of a `barcode` may have.
pub const BARCODE_CHARS: std::ops::RangeInclusive<usize> = 1..=48;

/// What the `height` of a `barcode` may be, in dots.
pub const BARCODE_HEIGHTS: std::ops::RangeInclusive<u8> = 16..=255;

/// The `height` of a `barcode` that gives none.
pub const DEFAULT_BARCODE_HEIGHT: u8 = 80;

/// One print element: those of version 1 ([`crate::Item`]) and what version 2 has more.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Item {
    Text {
        text: String,
        #[serde(default)]
        align: Align,
        #[serde(default)]
        bold: bool,
        /// One of the four sizes (default `normal`), or `width` and `height`, not both.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<Size>,
        #[serde(default, skip_serializing_if = "crate::is_false")]
        condensed: bool,
        /// One of [`TEXT_SCALES`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u8>,
        #[serde(default, skip_serializing_if = "crate::is_false")]
        underline: bool,
        /// White on black.
        #[serde(default, skip_serializing_if = "crate::is_false")]
        inverse: bool,
    },
    Pair {
        left: String,
        right: String,
        #[serde(default)]
        bold: bool,
        #[serde(default, skip_serializing_if = "crate::is_false")]
        condensed: bool,
    },
    Rule {
        #[serde(default = "crate::default_rule_ch")]
        ch: String,
    },
    Table {
        /// [`TABLE_COLUMNS`] of them.
        columns: Vec<Column>,
        /// Each has a cell for each column.
        rows: Vec<Vec<Cell>>,
        #[serde(default, skip_serializing_if = "crate::is_false")]
        condensed: bool,
    },
    Qr {
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<u8>,
    },
    Image {
        /// A PNG file in base64, [`MAX_IMAGE_DATA`] at most.
        data: String,
        #[serde(default)]
        align: Align,
        /// The most dots across the paper it takes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width_dots: Option<u16>,
    },
    /// A logo of the printer's own memory.
    Logo {
        /// 1 to 255 (default 1).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        number: Option<u8>,
    },
    /// A Code 128 bar code.
    Barcode {
        /// [`BARCODE_CHARS`] characters, space to `~`.
        data: String,
        /// One of [`BARCODE_HEIGHTS`] (default [`DEFAULT_BARCODE_HEIGHT`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u8>,
        /// Default `below`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<BarcodeText>,
    },
    Feed {
        lines: u8,
    },
    // Not unit variants: as in version 1.
    Cut {},
    Drawer {},
}

/// A column of a `table`: its `width` in characters or its `share` of the line, one of the two, and
/// the same one for every column of the table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Column {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share: Option<u16>,
    #[serde(default)]
    pub align: Align,
}

/// A cell of a `table`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cell {
    pub text: String,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub bold: bool,
    /// Never broken, a sum of money for one.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub nowrap: bool,
}

impl Item {
    /// A plain line of text.
    pub fn text(text: impl Into<String>) -> Item {
        Item::Text {
            text: text.into(),
            align: Align::Left,
            bold: false,
            size: None,
            condensed: false,
            width: None,
            height: None,
            underline: false,
            inverse: false,
        }
    }

    /// The item's `kind` as it is written in JSON.
    pub fn kind(&self) -> &'static str {
        match self {
            Item::Text { .. } => "text",
            Item::Pair { .. } => "pair",
            Item::Rule { .. } => "rule",
            Item::Table { .. } => "table",
            Item::Qr { .. } => "qr",
            Item::Image { .. } => "image",
            Item::Logo { .. } => "logo",
            Item::Barcode { .. } => "barcode",
            Item::Feed { .. } => "feed",
            Item::Cut {} => "cut",
            Item::Drawer {} => "drawer",
        }
    }
}

/// The same item, with none of what version 2 has more.
impl From<crate::Item> for Item {
    fn from(item: crate::Item) -> Item {
        use crate::Item as V1;
        match item {
            V1::Text {
                text,
                align,
                bold,
                size,
            } => Item::Text {
                text,
                align,
                bold,
                size: Some(size),
                condensed: false,
                width: None,
                height: None,
                underline: false,
                inverse: false,
            },
            V1::Pair { left, right, bold } => Item::Pair {
                left,
                right,
                bold,
                condensed: false,
            },
            V1::Rule { ch } => Item::Rule { ch },
            V1::Qr { data, size } => Item::Qr { data, size },
            V1::Feed { lines } => Item::Feed { lines },
            V1::Cut {} => Item::Cut {},
            V1::Drawer {} => Item::Drawer {},
        }
    }
}

/// Where the data of a `barcode` is printed as letters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BarcodeText {
    #[default]
    Below,
    None,
}

/// `POST /v2/look` and `POST /v2/test`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LookRequest {
    pub schema_version: u32,
    pub printer: Printer,
    /// How long to wait, in milliseconds (clamped to the service's maximum, which is also the
    /// default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
}

/// A printer, described whole.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Printer {
    pub connection: Connection,
    pub profile: Profile,
}

/// How to reach a printer. The JSON form carries the kind in `kind`:
/// `{"kind": "tcp", "address": "192.0.2.10:9100"}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Connection {
    Tcp(Tcp),
    WindowsRaw(WindowsRaw),
    WindowsDriver(WindowsDriver),
    Serial(Serial),
    Usb(Usb),
    File(File),
}

/// The connection kinds this version of the contract knows (the `kind` of a [`Connection`]).
/// Which of them a service prints through is in [`About::connections`].
pub const CONNECTION_KINDS: &[&str] = &[
    "tcp",
    "windows_raw",
    "windows_driver",
    "serial",
    "usb",
    "file",
];

impl Connection {
    /// The connection's `kind` as it is written in JSON.
    pub fn kind(&self) -> &'static str {
        match self {
            Connection::Tcp(_) => "tcp",
            Connection::WindowsRaw(_) => "windows_raw",
            Connection::WindowsDriver(_) => "windows_driver",
            Connection::Serial(_) => "serial",
            Connection::Usb(_) => "usb",
            Connection::File(_) => "file",
        }
    }
}

/// A network ESC/POS printer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tcp {
    /// `host:port` (usually port 9100).
    pub address: String,
}

/// A printer of the Windows print system that takes ESC/POS bytes through its queue.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsRaw {
    /// The printer's Windows name, or `"@default"` (the default printer of the Windows account
    /// the service runs under, asked at every job).
    pub printer: String,
}

/// A printer of the Windows print system whose driver draws the page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsDriver {
    /// As [`WindowsRaw::printer`].
    pub printer: String,
    /// The font face to draw with; the service's usual monospace faces when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font: Option<String>,
    /// Margins inside the printable area the driver reports, 0 to 10 mm (default 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub margin_left_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub margin_right_mm: Option<f64>,
}

/// The speeds a serial connection may have (`baud`).
pub const BAUD_RATES: &[u32] = &[1200, 2400, 4800, 9600, 19200, 38400, 57600, 115200];

/// What `open_timeout_ms` may be.
pub const OPEN_TIMEOUT_MS: std::ops::RangeInclusive<u64> = 500..=30_000;

/// `open_timeout_ms` when it is left out.
pub const DEFAULT_OPEN_TIMEOUT_MS: u64 = 8_000;

/// A printer on a serial port, a Bluetooth one included.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Serial {
    /// `COM3`, `/dev/ttyS0`.
    pub port: String,
    /// One of [`BAUD_RATES`].
    pub baud: u32,
    /// 7 or 8 (default 8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_bits: Option<u8>,
    /// Default `none`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parity: Option<Parity>,
    /// 1 or 2 (default 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_bits: Option<u8>,
    /// Default `none`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow: Option<Flow>,
    /// Default `per_job`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<Hold>,
    /// How long the port may take to open, one of [`OPEN_TIMEOUT_MS`] (default
    /// [`DEFAULT_OPEN_TIMEOUT_MS`]). On a Bluetooth port the open is the connecting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_timeout_ms: Option<u64>,
}

/// The parity of a serial connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Parity {
    #[default]
    None,
    Even,
    Odd,
}

/// The flow control of a serial connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Flow {
    #[default]
    None,
    RtsCts,
    DtrDsr,
    XonXoff,
}

/// Who has a serial port, or a USB printer, between jobs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Hold {
    /// The port is opened for a job and closed after it: other programs may use it between jobs.
    #[default]
    PerJob,
    /// The service keeps the port for the jobs that follow; no other program can have it.
    KeepOpen,
}

/// A USB printer reached directly: by its serial number when it has one, else by the socket it is
/// plugged into. With neither: the only connected printer with this vendor and product (with two
/// such printers a job ends [`reason::USB_AMBIGUOUS`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Usb {
    pub vendor_id: u16,
    pub product_id: u16,
    /// The device's own serial number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    /// The socket, as the service's own device list names it (an opaque string).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_path: Option<String>,
    /// Default `per_job`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<Hold>,
}

/// A folder of the service's computer: one file per job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    pub dir: String,
}

/// How a printer prints QR codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Qr {
    /// The printer draws them itself.
    Native,
    /// The service draws them and sends a picture (`GS v 0`). A service that cannot do it (it has
    /// no [`feature::QR_PICTURE`]) refuses it `bad_printer`.
    Raster,
    /// The same by the older column picture (`ESC *`).
    BitImage,
    None,
}

/// How a printer prints bar codes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Barcode {
    /// The printer draws them itself (`GS k`).
    #[default]
    Native,
    /// The service draws them and sends a picture.
    Raster,
    /// Not at all: the data is printed as text.
    None,
}

/// Whether a printer prints images.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Images {
    /// As the pictures the service draws.
    #[default]
    Picture,
    /// Not at all: an image is skipped.
    None,
}

/// How a printer is told to print a logo of its own memory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredLogo {
    /// It has none: a logo is skipped.
    #[default]
    None,
    /// `FS p`.
    FsP,
    /// `GS ( L`, function 69.
    GsParenL,
}

/// How a printer beeps.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Beep {
    /// It does not.
    #[default]
    None,
    /// At the character BEL.
    Bel,
    /// At `ESC B`.
    EscB,
}

/// How a printer is told how dark to print.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DensityCommand {
    /// It is not: it prints as it is set.
    #[default]
    None,
    /// `GS ( K`, function 49.
    GsParenK,
    /// `DC2 #`.
    Dc2Hash,
}

impl DensityCommand {
    /// What [`Profile::density`] may be with it; nothing without a command.
    pub fn range(self) -> Option<std::ops::RangeInclusive<i16>> {
        match self {
            DensityCommand::None => None,
            DensityCommand::GsParenK => Some(-6..=8),
            DensityCommand::Dc2Hash => Some(0..=255),
        }
    }
}

/// What is done with a character the printer cannot print (the module's docs).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unencodable {
    /// Another one is printed instead, and the answer says so ([`JobAnswer::substituted`]).
    #[default]
    Substitute,
    /// The job is refused [`reason::CHAR_NOT_IN_CODE_PAGE`].
    Refuse,
    /// The service draws the line it is in ("The letters the service draws" in the module's docs).
    Draw,
}

/// How a printer is asked whether it is ready ("Is the printer ready" in the module's docs).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusQuery {
    /// It is not.
    #[default]
    None,
    /// By `DLE EOT` 1 to 4, which it answers with a byte each.
    DleEot,
}

/// What becomes of a job that stays in a Windows queue ("A job in a Windows queue" in the module's docs).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StuckJob {
    /// It stays there, and prints when the printer is put right.
    #[default]
    Leave,
    /// The service deletes it when the queue shows that it cannot be printed, or the wait runs out.
    Cancel,
}

/// What a printer can do, over a base (the table is in the module's docs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub base: Base,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chars_per_line: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chars_per_line_condensed: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dots_per_line: Option<u16>,
    /// 0: the printer is not told the width of its paper.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub print_area_dots: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_page: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_page_number: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut: Option<Cut>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qr: Option<Qr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qr_size: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub barcode: Option<Barcode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drawer: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub beep: Option<Beep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub density_command: Option<DensityCommand>,
    /// One of the command's [`DensityCommand::range`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub density: Option<i16>,
    /// One of [`TEXT_SCALES`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_text_scale: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<Images>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored_logo: Option<StoredLogo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_before: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_after: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut_after: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unencodable: Option<Unencodable>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<TextRender>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_font: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_font_bold: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<StatusQuery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_before_print: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_stuck_job: Option<StuckJob>,
}

impl Profile {
    /// The base as it is, no differences.
    pub fn of(base: Base) -> Profile {
        Profile {
            base,
            chars_per_line: None,
            chars_per_line_condensed: None,
            dots_per_line: None,
            print_area_dots: None,
            code_page: None,
            code_page_number: None,
            cut: None,
            qr: None,
            qr_size: None,
            barcode: None,
            drawer: None,
            beep: None,
            density_command: None,
            density: None,
            max_text_scale: None,
            image: None,
            stored_logo: None,
            feed_before: None,
            feed_after: None,
            cut_after: None,
            unencodable: None,
            text: None,
            text_font: None,
            text_font_bold: None,
            status: None,
            check_before_print: None,
            queue_stuck_job: None,
        }
    }
}

// ── answers: open (no `deny_unknown_fields`) ─────────────────────────────────

/// The outcome of a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The device took the bytes.
    Printed,
    /// `queue` mode: the job is in the printer's queue.
    Queued,
    /// `wait` mode: the wait ran out; the job stays in the queue and will be printed.
    AcceptedNotFinished,
    /// Not accepted; see `reason_code`. Nothing was queued.
    Refused,
    /// The device failed; see `reason_code`. The service does not retry it.
    Failed,
    /// The profile's `check_before_print`: the printer is not ready, `status` says why. Nothing was
    /// sent, and the same `job_id` prints when it is asked for again.
    NotReady,
    /// A value of a newer service that this version does not know. Never sent by this one.
    #[serde(other)]
    Unknown,
}

/// Whether a printer can print now ("Is the printer ready" in the module's docs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub ready: Ready,
    /// Why it is not; and what there is to say of one that is (`paper_low`), or that did not answer.
    #[serde(default)]
    pub reasons: Vec<StatusReason>,
    /// Where this is known from.
    pub source: StatusSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ready {
    Yes,
    No,
    /// Nobody could be asked, or nobody answered — or a value of a newer service that this version
    /// does not know.
    #[serde(other)]
    Unknown,
}

/// What is the matter with a printer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusReason {
    PaperOut,
    /// It still prints.
    PaperLow,
    CoverOpen,
    Offline,
    Error,
    CutterError,
    /// It was asked and did not answer, or not in the form it should.
    NoAnswer,
    /// It cannot be reached.
    NotConnected,
    /// What the Windows queue shows of the printer: somebody paused it.
    QueuePaused,
    /// The same: offline, or set to be used offline.
    QueueOffline,
    QueuePaperOut,
    QueuePaperJam,
    QueueDoorOpen,
    QueueUserIntervention,
    /// Any other trouble the queue shows; [`PrinterStatus::windows_queue`] has its words.
    QueueError,
    /// A value of a newer service that this version does not know. Never sent by this one.
    #[serde(other)]
    Unknown,
}

/// Where a [`Status`] is known from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusSource {
    /// The connection: whether it is made, and a serial port's CTS or DSR.
    PortSignal,
    /// The port status of a USB printer.
    UsbPortStatus,
    /// What the printer itself answered, or did not.
    PrinterAnswer,
    /// The flags of the Windows queue: what a driver told Windows, if it told anything.
    WindowsQueue,
    /// Nobody could be asked.
    None,
    /// A value of a newer service that this version does not know. Never sent by this one.
    #[serde(other)]
    Unknown,
}

/// The answer about a job (`POST /v2/print`, `POST /v2/test`). The fields are those of the
/// version 1 answer ([`crate::JobAnswer`]), `job_id_reused`, and from `substituted` on how
/// the paper differs from what was asked. In the answer to a repeated `job_id` those are of the job
/// that is printed, the first one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobAnswer {
    pub schema_version: u32,
    pub outcome: Outcome,
    /// One of [`reason`] for `refused` and `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    /// Human-readable detail (English). Not for parsing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_text: Option<String>,
    /// The caller's `job_id`, or one the service made up.
    pub job_id: String,
    /// The index (from 0) of the item a refusal is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_index: Option<usize>,
    /// The index (from 0) of the record of a batch of labels a refusal is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_index: Option<usize>,
    /// The character a `char_not_in_code_page` refusal is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character: Option<String>,
    /// Items that were skipped because the printer cannot do them (`cut`, `drawer`); the
    /// profile's `cut_after` has the index after the last item.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedItem>,
    /// `true` when this request repeated an accepted `job_id`: nothing new was printed.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub duplicate: bool,
    /// `true` when the `job_id` was that of an earlier job that printed something else: this one was
    /// taken as a new job. The caller gives two jobs one id, which it should not.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub job_id_reused: bool,
    /// `windows_driver` only, once the job was handed to the Windows queue: the pages its drawing
    /// took.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pages: Option<u32>,
    /// `"@default"` only: the Windows printer this job went to (or was refused by).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_printer: Option<String>,
    /// What the printer could not print and was replaced; left out when nothing was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub substituted: Option<Substituted>,
    /// How many texts of a label that the service drew had more lines than their place holds and lost
    /// their end (each record's own in a batch); left out when none did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texts_cut: Option<usize>,
    /// A QR code the service drew was drawn at this many dots a module, not at the size asked; of
    /// several such codes, the smallest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qr_size_used: Option<u8>,
    /// A QR code did not fit the paper: its data was printed as text.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub qr_as_text: bool,
    /// A bar code did not fit the paper, or the profile has none: its data was printed as text.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub barcode_as_text: bool,
    /// The job asked for a beep, and the printer has none in its profile.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub beep_unsupported: bool,
    /// Letters were asked larger than the profile's `max_text_scale`, and printed at that scale.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub text_scale_lowered: bool,
    /// An `image` item was skipped (it is in `skipped` too): the printer's profile has none.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub image_skipped: bool,
    /// The same of a `logo` item.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub logo_skipped: bool,
    /// `not_ready` only: what the printer was found to be.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    /// `wait` mode, a job handed to a Windows queue: what was seen of it there. In `queue` mode only
    /// `cancelled`, to a repeat of a job that the service deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueueSeen>,
}

/// What was seen of a job in a Windows queue ("A job in a Windows queue" in the module's docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueSeen {
    /// It left the queue, or is marked printed there.
    Delivered,
    /// It was still there when the wait ran out.
    Waiting,
    /// It is there, and the queue shows that it cannot be printed now.
    Stuck,
    /// The service deleted it from the queue.
    Cancelled,
    /// Somebody else did.
    Deleted,
    /// A value of a newer service that this version does not know. Never sent by this one.
    #[serde(other)]
    Unknown,
}

/// What a job would put on paper (`POST /v2/preview`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Preview {
    pub schema_version: u32,
    /// The width the job was laid out for ([`Profile::chars_per_line`]).
    pub chars_per_line: u16,
    /// From the top of the paper to its end.
    pub lines: Vec<PreviewLine>,
    /// As [`JobAnswer`] would say them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub substituted: Option<Substituted>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qr_size_used: Option<u8>,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub qr_as_text: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub barcode_as_text: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub beep_unsupported: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub text_scale_lowered: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub image_skipped: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub logo_skipped: bool,
}

/// One printed line of a [`Preview`], or the place of a code or a picture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewLine {
    pub kind: PreviewKind,
    /// `text`: the line as it is printed. `qr`, `barcode`: the data. `image`, `logo`: `[image 120x80]`,
    /// `[logo 1]`.
    pub text: String,
    #[serde(default)]
    pub align: Align,
    /// Every letter of the line is bold (a table's line may have only some).
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub bold: bool,
    /// The letters are this many times as wide and as high ([`Item::Text`]'s `width` and `height`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<[u8; 2]>,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub underline: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub inverse: bool,
    /// Left out when the letters are of the usual size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub double: Option<Double>,
    /// In the small font.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub condensed: bool,
    /// `qr`, `barcode`: the dots of one module, as it would be drawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u8>,
    /// `barcode`: the height of the bars, in dots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u8>,
}

/// What a [`PreviewLine`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewKind {
    Text,
    Qr,
    Barcode,
    Image,
    Logo,
    /// A value of a newer service that this version does not know. Never sent by this one.
    #[serde(other)]
    Unknown,
}

/// Which way the letters of a [`PreviewLine`] are twice their size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Double {
    Height,
    Width,
    Both,
    /// A value of a newer service that this version does not know. Never sent by this one.
    #[serde(other)]
    Unknown,
}

/// The characters of a job that were printed as something else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Substituted {
    /// How many characters of the job's texts were replaced (the character of a `rule` counts
    /// once).
    pub count: usize,
    /// Which ones: the first different ones, 8 at most, with a space between them: `"і ґ"`.
    pub characters: String,
}

/// An item that was skipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedItem {
    pub index: usize,
    pub kind: String,
}

/// What the service knows about a printer's device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// The last look or job reached the device.
    Ready,
    /// The device was reached and [`PrinterStatus::status`] says `no`: the line its flow control
    /// obeys is low (a serial port with `rts_cts` or `dtr_dsr`), or it said so itself.
    NotReady,
    /// The last look or job could not reach the device.
    Unreachable,
    /// The last look did not finish in time — or a value of a newer service that this version does
    /// not know.
    #[serde(other)]
    Unknown,
}

/// [`Base`] as an answer says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaperBase {
    #[serde(rename = "58mm")]
    Mm58,
    #[serde(rename = "80mm")]
    Mm80,
    /// A value of a newer service that this version does not know. Never sent by this one.
    #[serde(rename = "unknown", other)]
    Unknown,
}

/// [`Cut`] as an answer says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cutter {
    None,
    Partial,
    Full,
    /// A value of a newer service that this version does not know. Never sent by this one.
    #[serde(other)]
    Unknown,
}

/// [`Qr`] as an answer says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QrDrawing {
    Native,
    Raster,
    BitImage,
    None,
    /// A value of a newer service that this version does not know. Never sent by this one.
    #[serde(other)]
    Unknown,
}

/// The capabilities the service lays jobs out with: the request's profile over its base.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub base: PaperBase,
    pub chars_per_line: u16,
    /// `cp866`, `cp1125` or `cp1251`; `unicode` for `windows_driver`.
    pub code_page: String,
    /// The number the printer knows that code page by; 0 for `windows_driver`.
    pub code_page_number: u8,
    pub cut: Cutter,
    pub qr: QrDrawing,
    pub drawer: bool,
    /// The width of the paper each job of items tells the printer ([`Profile::print_area_dots`]); 0:
    /// it is not told. `None`: an older service, which tells it to none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub print_area_dots: Option<u16>,
}

/// A described printer after a fresh look (`POST /v2/look`). Times are UTC, RFC 3339.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrinterStatus {
    pub schema_version: u32,
    /// The printer's key: which queue it is (the module's docs).
    pub name: String,
    /// The `kind` of its connection.
    pub method: String,
    pub state: State,
    /// What this look found, in words, when there is something to say beyond `state`: why the
    /// printer cannot be reached, what a serial port's lines show. Human-readable (English), not
    /// for parsing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_text: Option<String>,
    /// Whether it can print now. `None`: an older service, which does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    /// Jobs accepted and not finished yet (the one being printed included), whoever sent them.
    pub queued: usize,
    pub capabilities: Capabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_printed_at: Option<String>,
    /// `windows_driver` only, when this look measured it: the driver's page, and the grid and font
    /// the service draws on it for this description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<DriverPage>,
    /// `"@default"` only: the Windows printer that was the default one at the last look or job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_printer: Option<String>,
    /// `windows_raw` and `windows_driver`, when this look read the Windows queue: what it shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows_queue: Option<WindowsQueue>,
}

/// What a Windows queue shows of its printer. No flags is not "ready": many drivers set none, whatever
/// is the matter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsQueue {
    /// The flags that are set, in words: `"paper out"`, `"printing"`. Not for parsing.
    #[serde(default)]
    pub flags: Vec<String>,
    /// How many jobs are in it, any program's. `None`: it did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<u32>,
}

/// What a printer's Windows driver said of its page, and the character grid and font on it. The
/// fields are those of [`crate::DriverPage`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DriverPage {
    pub printable_width_px: u32,
    pub printable_height_px: u32,
    pub printable_width_mm: f64,
    pub dpi_x: u32,
    pub dpi_y: u32,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
    pub font: String,
    pub font_height_px: u32,
}

/// The names in [`About::features`]: the abilities added since the first form of this version. A
/// caller that finds a name there may use what it stands for; a name it does not know is passed
/// over.
pub mod feature {
    /// The `serial` connection (Bluetooth printers too) and `GET /v2/system/serial`.
    pub const SERIAL: &str = "serial";
    /// The profile's `unencodable`, and `substituted` in the answers.
    pub const UNENCODABLE: &str = "unencodable";
    /// `raster` and `bit_image` of the profile's `qr`, its `dots_per_line`, and `qr_size_used` and
    /// `qr_as_text` in the answers.
    pub const QR_PICTURE: &str = "qr_picture";
    /// The `barcode` item, the profile's `barcode`, and `barcode_as_text` in the answers.
    pub const BARCODE: &str = "barcode";
    /// `condensed` of an item, and the profile's `chars_per_line_condensed`.
    pub const CONDENSED: &str = "condensed";
    /// A job's `beep`, the profile's `beep`, and `beep_unsupported` in the answers.
    pub const BEEP: &str = "beep";
    /// The profile's `density_command` and `density`.
    pub const DENSITY: &str = "density";
    /// `POST /v2/preview`.
    pub const PREVIEW: &str = "preview";
    /// `width` and `height` of a `text`, the profile's `max_text_scale`, and `text_scale_lowered` in
    /// the answers.
    pub const TEXT_SCALE: &str = "text_scale";
    /// `underline` of a `text`.
    pub const UNDERLINE: &str = "underline";
    /// `inverse` of a `text`.
    pub const INVERSE: &str = "inverse";
    /// The `table` item.
    pub const TABLE: &str = "table";
    /// The `image` item, the profile's `image`, and `image_skipped` in the answers.
    pub const IMAGE: &str = "image";
    /// The `logo` item, the profile's `stored_logo`, and `logo_skipped` in the answers.
    pub const LOGO: &str = "logo";
    /// `POST /v2/raw`. Not there when the service's settings leave raw jobs out.
    pub const RAW: &str = "raw";
    /// `status` in the answer to a look, the profile's `status` and `check_before_print`, and the
    /// outcome `not_ready`.
    pub const STATUS: &str = "status";
    /// The `usb` connection and `GET /v2/system/usb`.
    pub const USB: &str = "usb";
    /// The profile's `print_area_dots`, and the same in the capabilities of a look.
    pub const PRINT_AREA: &str = "print_area";
    /// `POST /v2/label` and the routes that begin with it, and `GET /v2/printers`.
    pub const LABEL: &str = "label";
    /// The profile's `text`, `text_font` and `text_font_bold`, and `draw` of its `unencodable`.
    pub const DRAWN_TEXT: &str = "drawn_text";
    /// What a Windows queue says: `queue` in the answer to a job, `windows_queue` in the one to a look,
    /// `check_before_print` for such a printer and in a label printer's profile, and
    /// `queue_stuck_job`. Not there in a service that has no Windows printers.
    pub const WINDOWS_QUEUE: &str = "windows_queue";
}

/// `GET /v2/about`: what this service is and what it can do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct About {
    pub schema_version: u32,
    /// The program's version, `0.1.0`.
    pub service_version: String,
    /// Which build it is: the version and the commit, `0.1.0+16706dfe` (`.dirty` after it: built
    /// from changed files; `+unknown`: not from a checkout). `None`: an older service, which does
    /// not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// The platform it is built for, as Rust names it: `x86_64-pc-windows-msvc`. `None`: an older
    /// service, which does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// `windows`, `linux`, or another system's name.
    pub platform: String,
    /// The contract versions it speaks.
    pub schemas: Vec<u32>,
    /// Whether a request may describe a printer; `false`: every request of this version that
    /// carries one is refused [`reason::DESCRIBED_PRINTER_OFF`].
    pub described_printers: bool,
    /// The connection kinds this service prints through.
    pub connections: Vec<String>,
    /// Abilities added since the first form of this version, by name ([`feature`]).
    pub features: Vec<String>,
    /// The keys of its settings file that it does not know and passed over: the file is a newer
    /// service's, or a key is written wrong.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored_settings: Vec<String>,
    /// How many origins of web pages may call it (1 also when any page may); 0: it serves no page.
    /// A service from before this field, which leaves it out, serves none either.
    #[serde(default)]
    pub browser_origins: usize,
    /// The number of the Windows session it runs in, when it runs as a session's own service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<u32>,
    /// The address it listens on.
    pub listen: String,
}

/// Something a caller is about to use of a service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ability<'a> {
    /// The routes and bodies of a contract version ([`About::schemas`]).
    Schema(u32),
    /// A request that describes a printer with this `kind` of connection
    /// ([`About::connections`]).
    Connection(&'a str),
    /// One of [`feature`] ([`About::features`]).
    Feature(&'a str),
}

impl About {
    /// Whether the service that gave this answer has `what`. A caller asks this instead of
    /// comparing version numbers: what the answer does not list, the service cannot do.
    pub fn supports(&self, what: Ability<'_>) -> bool {
        match what {
            Ability::Schema(version) => self.schemas.contains(&version),
            Ability::Connection(kind) => {
                self.described_printers && self.connections.iter().any(|c| c == kind)
            }
            Ability::Feature(name) => self.features.iter().any(|f| f == name),
        }
    }
}

/// `GET /v2/printers`: the printers the service's settings name, without a fresh look at them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrinterList {
    pub schema_version: u32,
    /// The receipt printers, which version 1 prints on by these names: each with the fields and the
    /// values it has in `GET /v1/printers`, its `method` among them.
    pub printers: Vec<PrinterStatus>,
    /// The label printers ([`label`]); empty if the settings name none.
    pub label_printers: Vec<LabelPrinterInfo>,
    /// What the `font` of a label's text with `"render": "service"` may be here: the built-in fonts, and
    /// the files of the folder the settings name.
    pub fonts: Vec<String>,
}

/// A label printer the settings name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LabelPrinterInfo {
    pub name: String,
    /// `tspl` or `zpl`, or another one of a newer service.
    pub language: String,
    /// The `kind` of its connection: `tcp`, `usb`.
    pub connection: String,
    /// The size of the labels in it, if the settings say it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height_mm: Option<f64>,
}

/// `GET /v2/system/printers`: the printers the operating system knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemPrinterList {
    pub schema_version: u32,
    /// `false` on a build that has no such list (then `printers` is empty).
    pub supported: bool,
    pub printers: Vec<SystemPrinter>,
}

/// One printer the operating system knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemPrinter {
    /// The printer's name, as the `printer` of a `windows_raw` or `windows_driver` connection.
    pub name: String,
    pub driver: String,
    pub port: String,
    /// Whether it is the system's default printer (for the user the service runs as).
    pub default: bool,
}

/// `GET /v2/system/serial`: the serial ports the operating system knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerialPortList {
    pub schema_version: u32,
    /// `false` on a build that has no such list (then `ports` is empty).
    pub supported: bool,
    pub ports: Vec<SerialPortInfo>,
}

/// One serial port the operating system knows. Whether anything is connected to it, no list says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerialPortInfo {
    /// The port's name, as the `port` of a `serial` connection.
    pub port: String,
    /// What the system calls the device behind it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// A Bluetooth port: opening it connects to the printer. Left out when it is not one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bluetooth: bool,
}

/// `GET /v2/system/usb`: the USB printers connected to the service's computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsbPrinterList {
    pub schema_version: u32,
    /// `false` on a build that has no such list (then `printers` is empty).
    pub supported: bool,
    pub printers: Vec<UsbPrinterInfo>,
}

/// One connected device of the USB printer class. The first four fields are those of a `usb`
/// connection ([`Usb`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsbPrinterInfo {
    pub vendor_id: u16,
    pub product_id: u16,
    /// Left out when the device has none. (Printers of one cheap model may all have the same one.)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    /// Left out when the system does not tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_path: Option<String>,
    /// Who made it and what it is, in the printer's own words (its IEEE 1284 device id), when it can
    /// be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Whether the service could open it just now.
    pub can_open: bool,
    /// Why not. Human-readable (English), not stable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why_not: Option<String>,
}

/// An error that is not about a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorAnswer {
    pub schema_version: u32,
    pub reason_code: String,
    pub reason_text: String,
}
