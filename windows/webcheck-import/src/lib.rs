//! `prro-webcheck-import` — the cashiers of ONE WebCheck register, with the key files and key
//! passwords WebCheck already holds, registered on a gateway register (operator decision
//! 2026-12-15: on the parallel run and at migration the gateway works with the SAME cashier keys
//! and passwords as the shop's WebCheck, so nobody types them; only the registers the operator
//! names are moved).
//!
//! A migration from another program is a separate tool that calls the gateway's generic
//! `prro admin add-operator`; the gateway core reads no other program's data (owner's ruling
//! 2026-12-15). So this tool:
//!
//! * reads ONE file, `<WebCheck folder>\DB\<register>.db`, read-only and immutable, ONE
//!   statement ([`database::OPERATORS_QUERY`]) — [`database`];
//! * undoes WebCheck's password obfuscation in memory — [`password`];
//! * hands each cashier to the gateway: `prro.exe admin add-operator --if-absent
//!   --outcome-codes …`, the password on the child's STDIN only — [`gateway`];
//! * reports one line per cashier and the totals — [`import`].
//!
//! Whether a key opens, is valid now and is issued to this cashier is the GATEWAY's check, not
//! this tool's: it never opens a key file. Nothing it prints carries a password or a key path;
//! a tax number only as its last four digits.

/// Which build this is: `<package version>+<commit>` (`0.1.0+16706dfe`), `.dirty` after it when
/// the tree had changes, `<package version>+unknown` when git could not say (`build.rs`).
pub const BUILD_IDENTITY: &str = env!("PRRO_BUILD_IDENTITY");
/// The target triple this build is for (`--version`).
pub const BUILD_TARGET: &str = env!("PRRO_BUILD_TARGET");

pub mod database;
pub mod gateway;
pub mod import;
pub mod password;

/// The last four characters of a tax number — all a line shows of it.
pub fn last4(tax_number: &str) -> String {
    let n = tax_number.chars().count();
    tax_number.chars().skip(n.saturating_sub(4)).collect()
}
