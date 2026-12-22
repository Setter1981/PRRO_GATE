//! A register sent offline from the collector for a term, and that ended early: by the commands or
//! on the page, for one register, one installation or all; carried in every answer until a report
//! says it was done or the term is over, and never again after; and what the page says of it.

mod common;

use common::*;
use prro_collector::forced_offline::{self as forced, Which};
use prro_telemetry_contract as c;

const ID: &str = "0123456789abcdef0123456789abcdef";
const OTHER: &str = "11111111111111111111111111111111";
const OTHER_SECRET: &str = "fedcba9876543210fedcba9876543210";
const FN_A: &str = "4000000001";
const FN_B: &str = "4000000002";

fn on(fiscal_number: &str) -> Which<'_> {
    Which {
        install_id: Some(ID),
        fiscal_number: Some(fiscal_number),
    }
}

/// A report of `ID` with the registers A and B.
fn two(seq: u64) -> c::Report {
    let mut r = report(ID, seq, "0.2.2");
    r.registers = vec![register(1, FN_A, "ONLINE"), register(2, FN_B, "ONLINE")];
    r
}

/// Another installation's report, with the register `fiscal_number`.
async fn other(h: &H, seq: u64, fiscal_number: &str) -> Resp {
    let mut r = report(OTHER, seq, "0.2.2");
    r.registers = vec![register(1, fiscal_number, "ONLINE")];
    h.report_json(&serde_json::to_vec(&r).unwrap(), OTHER_SECRET)
        .await
}

/// What an answer asks of the registers: `(offline, seconds left)` and `(return)`.
fn asked(r: &Resp) -> (Vec<(String, u32)>, Vec<String>) {
    let advice = advice(r);
    (
        advice
            .forced_offline
            .into_iter()
            .map(|f| (f.fiscal_number, f.for_s))
            .collect(),
        advice
            .return_online
            .into_iter()
            .map(|r| r.fiscal_number)
            .collect(),
    )
}

fn advice(r: &Resp) -> c::Advice {
    assert_eq!(r.status, 200, "{}", r.body);
    let advice: c::Advice = serde_json::from_str(&r.body).unwrap();
    assert_eq!(
        (
            advice.forced_offline.is_empty(),
            advice.return_online.is_empty()
        ),
        (
            !r.body.contains("forced_offline"),
            !r.body.contains("return_online")
        ),
        "nothing wished: the answer an older collector gives"
    );
    advice
}

fn nothing() -> (Vec<(String, u32)>, Vec<String>) {
    (vec![], vec![])
}

fn offline(list: &[(&str, u32)]) -> (Vec<(String, u32)>, Vec<String>) {
    (
        list.iter().map(|(f, s)| (f.to_string(), *s)).collect(),
        vec![],
    )
}

fn outcome(fiscal_number: &str, wish: &str, code: &str) -> c::OfflineWishOutcome {
    c::OfflineWishOutcome {
        fiscal_number: fiscal_number.into(),
        wish: wish.into(),
        code: code.into(),
        at: "2026-12-14T08:00:00Z".into(),
    }
}

#[tokio::test]
async fn a_wish_is_carried_until_done_and_never_again() {
    let h = harness("").await;
    assert_eq!(asked(&h.report(&two(1)).await), nothing());
    other(&h, 1, "4000000009").await;
    let p = &h.st.pool;
    assert_eq!(
        forced::force(p, on(FN_A), 7_200, h.now()).await.unwrap(),
        1
    );
    let first = advice(&h.pulse(&pulse(ID, 1, None)).await).forced_offline;
    assert_eq!(first[0].for_s, 7_200, "the whole term");
    assert_eq!(asked(&other(&h, 2, "4000000009").await), nothing());

    // Refused: still carried, under the same id. An outcome of another id is not this wish's.
    let mut r = two(2);
    r.offline_wishes = vec![outcome(FN_A, "another", "DONE")];
    assert_eq!(asked(&h.report(&r).await), offline(&[(FN_A, 7_200)]));
    let mut r = two(3);
    r.offline_wishes = vec![outcome(FN_A, &first[0].wish, "NO_OFFLINE_CODES")];
    assert_eq!(advice(&h.report(&r).await).forced_offline, first);

    // Done: that report's own answer is without it, and so is every later one, whatever they say.
    let mut r = two(4);
    r.offline_wishes = vec![outcome(FN_A, &first[0].wish, "DONE")];
    assert_eq!(asked(&h.report(&r).await), nothing());
    let mut r = two(5);
    r.offline_wishes = vec![outcome(FN_A, &first[0].wish, "FAILED")];
    assert_eq!(asked(&h.report(&r).await), nothing());
    assert_eq!(asked(&h.report(&two(6)).await), nothing());

    // The same command anew is another wish.
    forced::force(p, on(FN_A), 60, h.now()).await.unwrap();
    let again = advice(&h.report(&two(7)).await).forced_offline;
    assert_eq!((again[0].for_s, again.len()), (60, 1));
    assert_ne!(again[0].wish, first[0].wish);
}

#[tokio::test]
async fn the_term_runs_from_the_command_and_a_return_takes_its_place() {
    let h = harness("").await;
    h.report(&two(1)).await;
    let p = &h.st.pool;
    let from = h.now();
    assert_eq!(
        forced::force(
            p,
            Which {
                install_id: Some(ID),
                ..Which::default()
            },
            600,
            from - chrono::Duration::seconds(599),
        )
        .await
        .unwrap(),
        2
    );
    assert_eq!(
        asked(&h.report(&two(2)).await),
        offline(&[(FN_A, 1), (FN_B, 1)])
    );
    // Over: not carried, though nobody has done it.
    forced::force(p, on(FN_A), 600, from - chrono::Duration::seconds(600))
        .await
        .unwrap();
    assert_eq!(asked(&h.report(&two(3)).await), offline(&[(FN_B, 1)]));

    // The return: it has no term, it replaces the go-offline, and is done once.
    assert_eq!(forced::end(p, on(FN_B), h.now()).await.unwrap(), 1);
    let back = advice(&h.report(&two(4)).await);
    assert!(back.forced_offline.is_empty(), "{back:?}");
    assert_eq!(back.return_online.len(), 1);
    assert_eq!(back.return_online[0].fiscal_number, FN_B);
    let mut r = two(5);
    r.offline_wishes = vec![outcome(FN_B, &back.return_online[0].wish, "DONE")];
    assert_eq!(asked(&h.report(&r).await), nothing());
}

/// Only registers a PC still has: one gone from the newest report has nobody to act on it.
#[tokio::test]
async fn which_registers_are_meant() {
    let h = harness("").await;
    h.report(&two(1)).await;
    other(&h, 1, FN_A).await;
    let p = &h.st.pool;
    let by_register = Which {
        fiscal_number: Some(FN_A),
        ..Which::default()
    };
    assert_eq!(forced::count(p, Which::default()).await.unwrap(), 3);
    assert_eq!(
        forced::force(p, by_register, 60, h.now()).await.unwrap(),
        2,
        "wherever it is"
    );
    for nobody in [
        on("4999999999"),
        Which {
            install_id: Some("no-such"),
            ..Which::default()
        },
    ] {
        assert_eq!(forced::force(p, nobody, 60, h.now()).await.unwrap(), 0);
    }
    // Deleting an installation takes its wishes with it.
    assert!(prro_collector::store::delete_installation(p, ID)
        .await
        .unwrap());
    assert_eq!(h.count("SELECT COUNT(*) FROM offline_wishes").await, 1);
}

/// The block's rows: register, hold, last wish.
async fn rows(h: &H, cookie: &str) -> Vec<String> {
    let body = h.get(&format!("/install/{ID}"), Some(cookie)).await.body;
    let from = body.find("<h2>Офлайн за командою</h2>").expect("the block");
    let block = &body[from..from + body[from..].find("<form").unwrap()];
    block
        .split("<tr><td>")
        .skip(1)
        .map(|row| {
            row[..row.find("</td></tr>").unwrap()]
                .split("</td><td>")
                .skip(1)
                .collect::<Vec<_>>()
                .join(" | ")
        })
        .collect()
}

#[tokio::test]
async fn the_page_says_what_waits_what_stands_and_what_came_of_it() {
    // The harness's clock stands at 08:00 UTC; the shops' zone is two hours ahead.
    let h = harness("").await;
    h.report(&two(1)).await;
    let (cookie, csrf) = h.login().await;
    assert!(rows(&h, &cookie).await.is_empty(), "nothing wished");
    let path = format!("/install/{ID}/offline");
    let post = |form: String| {
        let (h, path, cookie) = (&h, &path, &cookie);
        async move { h.post_form(path, &form, Some(cookie)).await.status }
    };
    let ask = format!("register={FN_A}&for=2h&act=force");
    assert_eq!(post(format!("csrf=no&{ask}")).await, 403);
    let r = h
        .post_form(&path, &format!("csrf={csrf}&{ask}"), None)
        .await;
    assert_eq!(r.status, 303, "to the login page");
    for (bad, status) in [
        ("register=4000000001&for=0h&act=force", 400),
        ("register=4000000001&for=&act=force", 400),
        ("register=4000000001&for=2h&act=no", 400),
        ("register=4999999999&for=2h&act=force", 404),
    ] {
        assert_eq!(post(format!("csrf={csrf}&{bad}")).await, status, "{bad}");
    }
    assert_eq!(h.count("SELECT COUNT(*) FROM offline_wishes").await, 0);

    assert_eq!(post(format!("csrf={csrf}&{ask}")).await, 303);
    let until = |s: i64| {
        (h.now() + chrono::Duration::seconds(s))
            .with_timezone(&chrono_tz::Europe::Kyiv)
            .format("%H:%M")
            .to_string()
    };
    let what = format!("перевести в офлайн до {}", until(7_200));
    assert_eq!(rows(&h, &cookie).await, [format!("— | {what} — очікує")]);

    let wish = advice(&h.pulse(&pulse(ID, 1, None)).await).forced_offline[0]
        .wish
        .clone();
    let mut r = two(2);
    r.offline_wishes = vec![outcome(FN_A, &wish, "OFFLINE_DISABLED")];
    h.report(&r).await;
    assert_eq!(
        rows(&h, &cookie).await,
        [format!("— | {what} — відмовлено: офлайн для каси вимкнено")]
    );

    // Done, and the hold as the report says it.
    let held = c::OfflineSessionTiming {
        register_ordinal: 1,
        session: "01".repeat(16),
        state: "OPEN".into(),
        went_offline_by: Some("collector".into()),
        held_by: Some("collector".into()),
        held_until: Some(
            (h.now() + chrono::Duration::seconds(7_200))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        ),
        ..c::OfflineSessionTiming::default()
    };
    let mut r = two(3);
    r.offline_wishes = vec![outcome(FN_A, &wish, "DONE")];
    r.offline_sessions = vec![held.clone()];
    h.report(&r).await;
    let done = format!("{what} — виконано {}", until(0));
    assert_eq!(
        rows(&h, &cookie).await,
        [format!(
            "Офлайн за командою до {} (звідси) | {done}",
            until(7_200)
        )]
    );

    // A report without the hold: it is over, though the session goes on.
    let mut r = two(4);
    r.offline_sessions = vec![c::OfflineSessionTiming {
        held_by: None,
        held_until: None,
        ..held
    }];
    h.report(&r).await;
    assert_eq!(rows(&h, &cookie).await, [format!("— | {done}")]);

    // A term over without an answer, and every register returned by the form.
    forced::force(
        &h.st.pool,
        on(FN_B),
        600,
        h.now() - chrono::Duration::seconds(600),
    )
    .await
    .unwrap();
    assert_eq!(
        rows(&h, &cookie).await[1],
        format!(
            "— | перевести в офлайн до {} — строк минув, не виконано",
            until(0)
        )
    );
    assert_eq!(
        post(format!("csrf={csrf}&register=&act=return")).await,
        303
    );
    assert_eq!(
        rows(&h, &cookie).await,
        ["— | повернути — очікує", "— | повернути — очікує"]
    );
}

/// The commands, run as the developer runs them beside a serving collector.
#[tokio::test]
async fn the_commands_name_registers_and_all_asks_for_the_word() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let h = harness("").await;
    h.report(&two(1)).await;
    other(&h, 1, "4000000009").await;
    let config = h.dir.path().join("collector.toml");
    std::fs::write(
        &config,
        format!("database = {:?}\n", h.st.cfg.database.display().to_string()),
    )
    .unwrap();
    let run = |args: &[&str], typed: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_prro-collector"))
            .arg(args[0])
            .arg("--config")
            .arg(&config)
            .args(&args[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A command that does not ask may have gone already.
        let _ = child.stdin.take().unwrap().write_all(typed.as_bytes());
        let out = child.wait_with_output().unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    };
    let ok = |n: u32| (true, format!("ok, registers: {n}\n"));
    let of = |kind: &str| format!("SELECT COUNT(*) FROM offline_wishes WHERE kind = '{kind}'");
    let (force, back) = (of("FORCE"), of("RETURN"));

    assert_eq!(run(&["force-offline", "--register", FN_A], ""), ok(1));
    let term = "SELECT strftime('%s', until) - strftime('%s', set_at) FROM offline_wishes";
    assert_eq!(h.count(term).await, 7_200, "two hours when none is given");
    assert_eq!(
        run(&["force-offline", "--install-id", ID, "--for", "30m"], ""),
        ok(2)
    );
    assert_eq!(h.count(&force).await, 2);
    for args in [
        vec!["force-offline"],
        vec!["return-online"],
        vec!["force-offline", "--all", "--register", FN_A],
        vec!["force-offline", "--all", "--install-id", ID],
        vec!["force-offline", "--register", "4999999999"],
        vec!["force-offline", "--register", FN_A, "--for", "0h"],
    ] {
        assert!(!run(&args, "OFFLINE\n").0, "{args:?}");
    }
    // Every register: the word, or nothing.
    for typed in ["", "\n", "yes\n", "offline\n", "RETURN\n"] {
        assert!(!run(&["force-offline", "--all"], typed).0, "{typed:?}");
    }
    assert_eq!(h.count(&force).await, 2, "and nothing changed");
    assert_eq!(run(&["force-offline", "--all"], "OFFLINE\n"), ok(3));
    assert_eq!(h.count(&force).await, 3);
    assert_eq!(run(&["return-online", "--register", FN_B], ""), ok(1));
    assert!(!run(&["return-online", "--all"], "OFFLINE\n").0);
    assert_eq!(h.count(&back).await, 1);
    assert_eq!(run(&["return-online", "--all"], "RETURN\n"), ok(3));
    assert_eq!(h.count(&back).await, 3);
}
