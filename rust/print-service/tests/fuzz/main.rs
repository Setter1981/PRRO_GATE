//! The property tests of the print service. What they protect, the most important first: a receipt
//! is never printed twice and never lost silently, and the answer is true; money does not change on
//! paper; a text cannot become a printer command; one printer that hangs does not hold the others;
//! no input kills or stalls the service.
//!
//! - [`queue`] (Q) — generated requests to several printers at once, over fake devices and a clock
//!   that costs nothing;
//! - [`transport`] (T) — the bytes on the wire for any cutting, any "try again", any failure;
//! - [`status`] (S) — whether a printer is ready, against what it was when it was asked;
//! - [`usb`] (U) — which USB printer gets the job, when they come, go and look alike;
//! - [`receipt`] (R) — what is on paper, read back by a reader of our own ESC/POS commands;
//! - [`drawn_lines`] (D) — the same of a receipt whose letters the service draws;
//! - [`same`] (M) — version 2 prints what version 1 prints;
//! - [`labels`] (L) — the commands of a label, read back in both of its languages;
//! - [`requests`] (P) — damaged requests and settings;
//! - [`versions`] (V) — callers and services of different versions.
//!
//! `PRINT_FUZZ_CASES` is the number of cases of each property, 64 without it. The seeds of cases
//! that failed once are in `regressions/`.

mod codes;
mod common;
mod drawn_lines;
mod fake;
mod images;
mod jobs;
mod labels;
mod paper;
mod queue;
mod receipt;
mod requests;
mod same;
mod status;
mod tables;
mod transport;
mod usb;
mod versions;
