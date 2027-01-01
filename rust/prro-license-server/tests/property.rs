//! Any sequence of checks (two tax numbers named for one register), a clock that moves forward,
//! extensions, benefits, dates, trials given again, corrections of the owner and delegations: what
//! the server hands out is always within the rules.
//!
//! `LICENCE_FUZZ_CASES` (256 by default) is the number of sequences. The model below computes the
//! terms by its own arithmetic, not by the server's functions.
//!
//! A rule's message begins as a standard one does ("assertion failed"): the build server's log
//! filter keeps only such lines, and a red run must say which rule was broken.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Utc};
use common::*;
use proptest::prelude::*;
use prro_license_contract::*;
use prro_license_server::actions::{change_term, set_tax_number, trial_again, Basis, Change};
use prro_license_server::keys::{install_delegation, make_delegation};
use prro_license_server::store::{one_register, terms};
use prro_license_server::term::replay;

/// Two production registers and a test one.
const REGISTERS: [&str; 3] = ["4000000001", "4000000002", "4000000003"];
const TEST_REGISTER: usize = 2;
const TAXES: [&str; 2] = ["12345678", "99999999"];
/// A licence is in force from so many hours before its issue, or before its trial began: for a PC
/// whose clock runs slow. The model's own number, not the server's.
const SLOW_CLOCK_HOURS: i64 = 24;

#[derive(Debug, Clone)]
enum Op {
    /// A register, and which of [`TAXES`] the check names.
    Check(usize, usize),
    /// A person says whose it is.
    Correct(usize, usize),
    /// Minutes.
    Advance(i64),
    Extend(usize, u32),
    BenefitMonths(usize, u32),
    /// Days from today.
    BenefitUntil(usize, i64),
    /// Days from today; it may cut the term short.
    SetUntil(usize, i64),
    TrialAgain(usize),
    /// It begins so many days from now and lasts so many.
    Delegate(i64, u32),
}

fn op() -> impl Strategy<Value = Op> {
    let r = 0..REGISTERS.len();
    prop_oneof![
        8 => (r.clone(), 0..TAXES.len()).prop_map(|(r, t)| Op::Check(r, t)),
        1 => (r.clone(), 0..TAXES.len()).prop_map(|(r, t)| Op::Correct(r, t)),
        // From a minute to 25 days.
        6 => (1i64..36_000).prop_map(Op::Advance),
        2 => (r.clone(), 1u32..5).prop_map(|(r, m)| Op::Extend(r, m)),
        1 => (r.clone(), 1u32..3).prop_map(|(r, m)| Op::BenefitMonths(r, m)),
        1 => (r.clone(), 0i64..60).prop_map(|(r, d)| Op::BenefitUntil(r, d)),
        1 => (r.clone(), -10i64..60).prop_map(|(r, d)| Op::SetUntil(r, d)),
        1 => r.prop_map(Op::TrialAgain),
        2 => (-5i64..6, 1u32..120).prop_map(|(from, days)| Op::Delegate(from, days)),
    ]
}

/// What the model knows of a production register.
#[derive(Default)]
struct Model {
    /// The tax number of its first check, or what a person said after it.
    owner: Option<&'static str>,
    paid_until: Option<NaiveDate>,
    /// How many times a person gave the trial again.
    given_again: usize,
    /// The beginnings of the trials its answers and licences named.
    trials: BTreeSet<DateTime<Utc>>,
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn add_months(d: NaiveDate, n: u32) -> NaiveDate {
    let (mut y, mut m) = (d.year(), d.month());
    for _ in 0..n {
        m += 1;
        if m == 13 {
            (y, m) = (y + 1, 1);
        }
    }
    NaiveDate::from_ymd_opt(y, m, d.day().min(days_in_month(y, m))).unwrap()
}

/// The term's last moment: three days of grace after the last paid one, Kyiv's midnight.
fn term_ends(paid_until: NaiveDate) -> DateTime<Utc> {
    let after = paid_until + Duration::days(4);
    chrono_tz::Europe::Kyiv
        .from_local_datetime(&after.and_hms_opt(0, 0, 0).unwrap())
        .unwrap()
        .with_timezone(&Utc)
}

fn today(now: DateTime<Utc>) -> NaiveDate {
    now.with_timezone(&chrono_tz::Europe::Kyiv).date_naive()
}

async fn run(ops: Vec<Op>) -> Result<(), TestCaseError> {
    let h = harness_without_delegation("").await;
    let mut model: Vec<Model> = REGISTERS.iter().map(|_| Model::default()).collect();
    let mut delegations: Vec<(DateTime<Utc>, DateTime<Utc>)> = Vec::new();
    // serial -> the exact text it was first handed out with.
    let mut handed: BTreeMap<u64, String> = BTreeMap::new();
    let key = h.st.key.as_ref().unwrap().public_hex().to_string();
    for op in ops {
        let now = h.now();
        match op {
            Op::Advance(minutes) => h.clock.advance(Duration::minutes(minutes)),
            Op::Delegate(from, days) => {
                let begins = now + Duration::days(from);
                let d = make_delegation(&h.root_pkcs8, &key, begins, days).unwrap();
                let text = serde_json::to_string(&d).unwrap();
                if install_delegation(&h.st, "fuzz", &text).await.is_ok() {
                    delegations.push((begins, begins + Duration::days(i64::from(days))));
                }
            }
            Op::TrialAgain(r) => {
                if trial_again(&h.st, "fuzz", REGISTERS[r], "").await.is_ok() {
                    model[r].given_again += 1;
                }
            }
            Op::Extend(r, _) | Op::BenefitMonths(r, _) => {
                let (m, basis) = match op {
                    Op::Extend(_, m) => (m, Basis::Paid),
                    Op::BenefitMonths(_, m) => (m, Basis::Benefit),
                    _ => unreachable!(),
                };
                let done =
                    change_term(&h.st, "fuzz", REGISTERS[r], Change::Months(m), basis, "").await;
                if done.is_ok() {
                    let day = today(now);
                    let from = model[r].paid_until.filter(|p| *p >= day).unwrap_or(day);
                    model[r].paid_until = Some(add_months(from, m));
                }
            }
            Op::BenefitUntil(r, d) | Op::SetUntil(r, d) => {
                let to = today(now) + Duration::days(d);
                let basis = match op {
                    Op::SetUntil(..) => Basis::Manual,
                    _ => Basis::Benefit,
                };
                let done =
                    change_term(&h.st, "fuzz", REGISTERS[r], Change::Until(to), basis, "").await;
                if done.is_ok() {
                    model[r].paid_until = Some(to);
                }
            }
            Op::Correct(r, t) => {
                let done = set_tax_number(&h.st, "fuzz", REGISTERS[r], TAXES[t], "x").await;
                prop_assert_eq!(done.is_ok(), model[r].owner.is_some());
                if done.is_ok() {
                    model[r].owner = Some(TAXES[t]);
                }
            }
            Op::Check(r, t) => {
                let mut asked = reg(REGISTERS[r]);
                asked.tax_number = TAXES[t].into();
                asked.production = r != TEST_REGISTER;
                let a = h.ask(asked).await;
                if r == TEST_REGISTER {
                    prop_assert!(
                        a.state == RegisterState::NotNeeded && a.licence.is_none(),
                        "assertion failed: a test register got {a:?}"
                    );
                    continue;
                }
                let m = &mut model[r];
                let owner = *m.owner.get_or_insert(TAXES[t]);
                let trials_before = m.trials.len();
                // A trial the answer names counts like one a licence names.
                m.trials
                    .extend(a.trial_until.map(|t| t - Duration::days(14)));
                if owner != TAXES[t] {
                    prop_assert!(
                        a.notice.is_some() && m.trials.len() == trials_before,
                        "assertion failed: a stranger's check began a trial, or was not told: {a:?}"
                    );
                }
                let paid_ends = m.paid_until.map(term_ends);
                let can_issue = delegations
                    .iter()
                    .any(|(from, to)| *from <= now && now < *to);
                let Some(signed) = a.licence else {
                    prop_assert!(
                        !(can_issue && paid_ends.is_some_and(|e| now < e)),
                        "assertion failed: a paid register got no licence: {a:?}"
                    );
                    continue;
                };
                let l = verify(&signed, &[h.root], now);
                prop_assert!(
                    l.is_ok(),
                    "assertion failed: the contract refuses it: {l:?}"
                );
                let l = l.unwrap();
                prop_assert!(
                    in_force(&l, now),
                    "assertion failed: handed out, not in force: {l:?}"
                );
                prop_assert_eq!(&l.fiscal_number, REGISTERS[r]);
                // The trial's beginning, or a term licence's issue.
                let begins = l.valid_from + Duration::hours(SLOW_CLOCK_HOURS);
                if l.kind == LicenceKind::Trial {
                    m.trials.insert(begins);
                } else {
                    prop_assert_eq!(begins, l.issued_at, "a term licence's beginning");
                }
                prop_assert!(
                    m.trials.len() <= 1 + m.given_again,
                    "assertion failed: trials {:?}, given again {}",
                    m.trials,
                    m.given_again
                );
                let trial_runs = m.trials.iter().any(|t| now <= *t + Duration::days(14));
                prop_assert!(
                    trial_runs || paid_ends.is_some_and(|e| now <= e),
                    "assertion failed: no term and no trial, and a licence: {l:?}"
                );
                // (One of the former owner is answered only while no other can be issued: without a
                // delegation, or in the last second of the term or the trial.)
                let last_second = paid_ends == Some(now)
                    || m.trials.iter().any(|t| *t + Duration::days(14) == now);
                let known = handed.get(&l.serial);
                if known.is_none() || (can_issue && !last_second) {
                    prop_assert_eq!(&l.tax_number, owner, "assertion failed: whose it is");
                }
                if let Some(text) = known {
                    prop_assert_eq!(text, &signed.licence, "a serial means one text");
                    continue;
                }
                let last = handed.keys().next_back().copied().unwrap_or(0);
                prop_assert!(
                    l.serial > last,
                    "assertion failed: serial {} after {last}",
                    l.serial
                );
                handed.insert(l.serial, signed.licence.clone());
                prop_assert_eq!(l.issued_at, now);
                prop_assert!(
                    l.valid_to <= l.issued_at + Duration::days(40),
                    "assertion failed: longer than 40 days: {l:?}"
                );
                let ends = match l.kind {
                    LicenceKind::Trial => begins + Duration::days(14),
                    _ => paid_ends.unwrap_or(DateTime::<Utc>::MIN_UTC),
                };
                prop_assert!(
                    l.valid_to <= ends,
                    "assertion failed: it outlives the term's end {ends}: {l:?}"
                );
            }
        }
        let mut conn = h.st.pool.acquire().await.unwrap();
        for (r, m) in model.iter().enumerate() {
            let Some(found) = one_register(&mut conn, REGISTERS[r]).await.unwrap() else {
                continue;
            };
            let log = terms(&mut conn, REGISTERS[r]).await.unwrap();
            let rows: Vec<_> = log.into_iter().map(|t| t.row).collect();
            prop_assert_eq!(
                replay(&rows),
                Ok(found.paid_until),
                "the log does not give paid_until"
            );
            prop_assert_eq!(found.paid_until, m.paid_until, "the model's own arithmetic");
            prop_assert_eq!(found.tax_number.as_deref(), m.owner, "whose it is");
        }
    }
    // What was issued and what was handed out are the same.
    prop_assert_eq!(
        h.count("SELECT COUNT(*) FROM licences").await,
        handed.len() as i64
    );
    Ok(())
}

fn config() -> ProptestConfig {
    let cases = std::env::var("LICENCE_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(256);
    ProptestConfig {
        cases,
        // A failing sequence is printed, not written into the source tree.
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn whatever_happens_every_licence_is_within_the_rules(
        ops in proptest::collection::vec(op(), 1..60)
    ) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(run(ops))?;
    }
}
