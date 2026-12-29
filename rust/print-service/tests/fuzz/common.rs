//! Running a property, the clock, and asking the service.

use std::cell::Cell;
use std::fmt::Debug;
use std::future::Future;

use axum::body::Body;
use axum::http::{HeaderMap, Request};
use axum::Router;
use proptest::prelude::*;
use proptest::test_runner::{FileFailurePersistence, TestRunner};
use serde_json::Value;
use tower::ServiceExt;

/// What a property found wrong, in words.
pub type Verdict = Result<(), String>;

pub fn ok(holds: bool, else_say: impl FnOnce() -> String) -> Verdict {
    if holds {
        Ok(())
    } else {
        Err(else_say())
    }
}

/// How many cases each property has.
pub fn cases() -> u32 {
    let given = std::env::var("PRINT_FUZZ_CASES").ok();
    given.and_then(|n| n.parse().ok()).unwrap_or(64)
}

/// How many cases of a property had in them what the property is there for: a generator that almost
/// never makes it proves nothing. [`check_met`] sees to it that one case in `once_in` had, and has the
/// rule for that number.
pub struct Tally {
    what: &'static str,
    once_in: u32,
    cases: Cell<u32>,
}

impl Tally {
    pub fn of(what: &'static str, once_in: u32) -> Tally {
        assert!(once_in <= 128, "{what}: see `check_met`");
        Tally {
            what,
            once_in,
            cases: Cell::new(0),
        }
    }

    /// Whether the case had it. Called once in a case.
    pub fn when(&self, there: bool) {
        self.cases.set(self.cases.get() + u32::from(there));
    }

    fn is_met(&self, of: u32) -> bool {
        self.cases.get() * self.once_in >= of
    }
}

/// The file of a property's seeds that failed once.
macro_rules! seeds {
    ($name:literal) => {
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fuzz/regressions/",
            $name,
            ".txt"
        )
    };
}
pub(crate) use seeds;

/// Try `property` on `cases` cases of `strategy`.
pub fn check_cases<S: Strategy>(
    cases: u32,
    seeds: &'static str,
    strategy: S,
    property: impl Fn(&S::Value) -> Verdict,
) where
    S::Value: Debug,
{
    let config = ProptestConfig {
        cases,
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(seeds))),
        max_shrink_iters: 3000,
        ..ProptestConfig::default()
    };
    let result = TestRunner::new(config).run(&strategy, |case| {
        property(&case).map_err(TestCaseError::fail)
    });
    if let Err(e) = result {
        let said = e.to_string();
        // All of it in lines a log keeps whole; the case itself would take hundreds.
        let words: Vec<&str> = said.split_whitespace().collect();
        let words: Vec<char> = words.join(" ").chars().collect();
        for (n, piece) in (1..).zip(words.chunks(270)) {
            println!("- {n}: {}", piece.iter().collect::<String>());
        }
        // The reason on the first line with the word a log is searched by.
        panic!("assertion of a property: {said}");
    }
}

pub fn check<S: Strategy>(seeds: &'static str, strategy: S, property: impl Fn(&S::Value) -> Verdict)
where
    S::Value: Debug,
{
    check_cases(cases(), seeds, strategy, property);
}

/// The most cases that are tried for the sake of the tallies.
const ENOUGH: u32 = 2048;

/// [`check`], and none of the `tallies` may be too rare.
///
/// The cases are drawn at random, so an honest run of 64 may have too few of something. It is no
/// failure then: as many cases more are tried, until every tally has its share or there were
/// [`ENOUGH`]. Every run of the gate has thus met each of them, and one that fails by chance is not to be
/// expected. The rule: the generator makes a thing at least four times as often as its tally asks, one
/// in 32 cases for `once_in` 128 (or in nearly every case, with a tally that asks for half of them).
/// Then `2048 / once_in = a` cases of [`ENOUGH`] are asked for, 16 at the least, and `4a` expected; by
/// Chernoff's bound fewer than `a` come with a probability below `exp(-(3 - ln 4) a)`, which is
/// `exp(-25.8)`, 6 in 10^12. How often a thing is made the line printed here says; look at it with
/// `PRINT_FUZZ_CASES=6400` when a generator is changed.
pub fn check_met<S: Strategy>(
    seeds: &'static str,
    strategy: S,
    tallies: &[&Tally],
    property: impl Fn(&S::Value) -> Verdict,
) where
    S::Value: Debug,
{
    // The cases that failed once come first in every round. They are not of the generator's making.
    let saved = std::fs::read_to_string(seeds).unwrap_or_default();
    let saved = saved.lines().filter(|l| l.starts_with("cc ")).count();
    let round = cases();
    let mut all = 0;
    loop {
        let tried = Cell::new(0);
        check_cases(round, seeds, &strategy, |case| {
            let before: Vec<u32> = tallies.iter().map(|t| t.cases.get()).collect();
            property(case)?;
            if tried.replace(tried.get() + 1) < saved {
                let counts = tallies.iter().zip(before);
                counts.for_each(|(tally, cases)| tally.cases.set(cases));
            }
            Ok(())
        });
        all += round;
        // Fewer cases than this are somebody's own run.
        if round < 64 || all >= ENOUGH || tallies.iter().all(|t| t.is_met(all)) {
            break;
        }
    }
    are_met(tallies, all);
}

/// [`check`] of as many cases of each of the `kinds`. What a tally counts, one kind makes in every
/// case of it: that many there are, whatever is drawn.
pub fn check_kinds<V: Debug>(
    seeds: &'static str,
    kinds: &[BoxedStrategy<V>],
    tallies: &[&Tally],
    property: impl Fn(&V) -> Verdict,
) {
    let n = kinds.len() as u32;
    let each = cases().div_ceil(n);
    for kind in kinds {
        check_cases(each, seeds, kind, &property);
    }
    are_met(tallies, each * n);
}

fn are_met(tallies: &[&Tally], all: u32) {
    for tally in tallies {
        let (what, times, n) = (tally.what, tally.cases.get(), tally.once_in);
        println!("- {what}: {times} in {all} cases");
        assert!(
            all < 64 || tally.is_met(all),
            "assertion: too rare, {what}: {times} in {all} cases, not one in {n}"
        );
    }
}

/// Run `f` on a clock that moves only when nothing is left to do: a wait costs no time, and a case
/// goes the same way every time.
pub fn virtually<T>(f: impl Future<Output = T>) -> T {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(f)
}

/// The status and the body of the answer; `Null` when it is not JSON.
pub async fn ask(app: &Router, request: Request<Body>) -> (u16, Value) {
    let (code, _, answer) = ask_whole(app, request).await;
    (code, answer)
}

/// The same with the headers.
pub async fn ask_whole(app: &Router, request: Request<Body>) -> (u16, HeaderMap, Value) {
    let (head, body) = app.clone().oneshot(request).await.unwrap().into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let answer = serde_json::from_slice(&body).unwrap_or_default();
    (head.status.as_u16(), head.headers, answer)
}

pub async fn post(app: &Router, path: &str, body: impl Into<Body>) -> (u16, Value) {
    let request = Request::post(path)
        .header("content-type", "application/json")
        .body(body.into())
        .unwrap();
    ask(app, request).await
}

pub async fn post_json(app: &Router, path: &str, body: &Value) -> (u16, Value) {
    post(app, path, body.to_string()).await
}

pub async fn get(app: &Router, path: &str) -> (u16, Value) {
    ask(app, Request::get(path).body(Body::empty()).unwrap()).await
}

/// A field of an answer as text; empty when it has none.
pub fn word<'a>(answer: &'a Value, field: &str) -> &'a str {
    answer[field].as_str().unwrap_or_default()
}
