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

/// How often the cases of a property had in them what the property is there for: a generator that
/// almost never makes it proves nothing.
pub struct Tally {
    what: &'static str,
    times: Cell<u32>,
}

impl Tally {
    pub fn of(what: &'static str) -> Tally {
        Tally {
            what,
            times: Cell::new(0),
        }
    }

    pub fn add(&self, times: u32) {
        self.times.set(self.times.get() + times);
    }

    pub fn when(&self, there: bool) {
        self.add(u32::from(there));
    }

    /// Say it, and fail when it was seen less than once in `n` cases. The cases of a run are drawn at
    /// random: `n` is several times what the generator usually has, or a run fails by chance.
    pub fn once_in(self, n: u32) {
        let (what, times, all) = (self.what, self.times.get(), cases());
        println!("- {what}: {times} in {all} cases");
        // Fewer cases than this are somebody's own run.
        assert!(
            all < 64 || times * n >= all,
            "assertion: too rare, {what}: {times} in {all} cases, not one in {n}"
        );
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
