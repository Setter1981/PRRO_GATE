//! Another update channel wished for an installation: by the command or on its page, for one or for
//! all; named in every answer until a report shows it and never again after; taken back; and what
//! the page says while it waits, when the gateway refused it, and when nothing came of it.

mod common;

use common::*;
use prro_collector::channel;
use prro_telemetry_contract as c;

const ID: &str = "0123456789abcdef0123456789abcdef";
const OTHER: &str = "11111111111111111111111111111111";
const OTHER_SECRET: &str = "fedcba9876543210fedcba9876543210";
const WAITING: &str = "SELECT COUNT(*) FROM channel_wishes WHERE done_at IS NULL";

fn wish(r: &Resp) -> Option<String> {
    assert_eq!(r.status, 200, "{}", r.body);
    let advice: c::Advice = serde_json::from_str(&r.body).unwrap();
    assert_eq!(
        advice.update_channel.is_some(),
        r.body.contains("update_channel"),
        "nothing wished: the answer an older collector gives"
    );
    advice.update_channel
}

/// A report of `ID` whose gateway takes its updates from `channel`.
fn on(seq: u64, channel: &str) -> c::Report {
    let mut r = report(ID, seq, "0.2.2");
    r.updates = Some(c::Updates {
        enabled: true,
        channel: Some(channel.into()),
        ..c::Updates::default()
    });
    r
}

/// Another installation's report.
async fn other(h: &H, seq: u64, channel: &str) -> Resp {
    let mut r = on(seq, channel);
    r.install_id = OTHER.into();
    h.report_json(&serde_json::to_vec(&r).unwrap(), OTHER_SECRET)
        .await
}

fn some(channel: &str) -> Option<String> {
    Some(channel.into())
}

/// The channel's line of the page.
async fn line(h: &H, cookie: &str) -> String {
    let body = h.get(&format!("/install/{ID}"), Some(cookie)).await.body;
    let from = body.find("<p id=\"channel\">").expect("the line") + "<p id=\"channel\">".len();
    body[from..from + body[from..].find("</p>").unwrap()].to_string()
}

#[tokio::test]
async fn a_wish_is_named_until_a_report_shows_it_and_never_again() {
    let h = harness("").await;
    assert_eq!(wish(&h.report(&on(1, "demo")).await), None);
    other(&h, 1, "demo").await;
    let p = &h.st.pool;
    assert_eq!(
        channel::set(p, Some(ID), "pilot", h.now()).await.unwrap(),
        1
    );
    assert_eq!(wish(&h.pulse(&pulse(ID, 1, None)).await), some("pilot"));
    assert_eq!(wish(&h.report(&on(2, "demo")).await), some("pilot"));
    assert_eq!(wish(&other(&h, 2, "demo").await), None, "the other PC's");
    // The report that shows it is answered without it already.
    assert_eq!(wish(&h.report(&on(3, "pilot")).await), None);
    // … and a person who moves the channel on afterwards is not overruled.
    assert_eq!(wish(&h.report(&on(4, "demo")).await), None);
    assert_eq!(wish(&h.pulse(&pulse(ID, 2, None)).await), None);
    assert_eq!(h.count(WAITING).await, 0);

    // The same wish anew is another wish; one for the channel already shown has nothing to say.
    channel::set(p, Some(ID), "pilot", h.now()).await.unwrap();
    assert_eq!(wish(&h.report(&on(5, "demo")).await), some("pilot"));
    channel::set(p, Some(ID), "demo", h.now()).await.unwrap();
    assert_eq!(wish(&h.report(&on(6, "demo")).await), None);
}

#[tokio::test]
async fn wished_for_all_and_taken_back() {
    let h = harness("").await;
    h.report(&on(1, "demo")).await;
    other(&h, 1, "demo").await;
    let p = &h.st.pool;
    assert_eq!(channel::set(p, None, "pilot", h.now()).await.unwrap(), 2);
    assert_eq!(wish(&other(&h, 2, "demo").await), some("pilot"));
    assert_eq!(channel::clear(p, Some(ID)).await.unwrap(), 1);
    assert_eq!(wish(&h.report(&on(2, "demo")).await), None);
    assert_eq!(wish(&other(&h, 3, "demo").await), some("pilot"));
    assert_eq!(channel::clear(p, None).await.unwrap(), 1);
    assert_eq!(wish(&other(&h, 4, "demo").await), None);
    // An id not known: nothing wished, and the caller hears it.
    assert_eq!(
        channel::set(p, Some("no-such"), "pilot", h.now())
            .await
            .unwrap(),
        0
    );
    // Deleting an installation takes its wish with it.
    channel::set(p, Some(ID), "pilot", h.now()).await.unwrap();
    assert!(prro_collector::store::delete_installation(p, ID)
        .await
        .unwrap());
    assert_eq!(h.count("SELECT COUNT(*) FROM channel_wishes").await, 0);
}

#[tokio::test]
async fn the_page_says_what_waits_and_what_came_of_it() {
    let h = harness("").await;
    h.report(&report(ID, 1, "0.2.2")).await;
    let (cookie, csrf) = h.login().await;
    assert_eq!(
        line(&h, &cookie).await,
        "Канал: —",
        "a gateway from before"
    );
    let path = format!("/install/{ID}/channel");
    let form = format!("csrf={csrf}&channel=pilot&act=set");
    // By the form: one signed in, with the page's token, a channel's name.
    for (cookie, form) in [
        (None, form.as_str()),
        (Some(cookie.as_str()), "csrf=no&channel=pilot&act=set"),
    ] {
        let r = h.post_form(&path, form, cookie).await;
        assert!(r.status == 303 || r.status == 403, "{}", r.status);
    }
    for bad in ["channel=Pilot", "channel=a%2Fb", "channel=-x", "channel="] {
        let r = h
            .post_form(&path, &format!("csrf={csrf}&{bad}&act=set"), Some(&cookie))
            .await;
        assert_eq!(r.status, 400, "{bad}");
    }
    assert_eq!(h.count(WAITING).await, 0);
    assert_eq!(h.post_form(&path, &form, Some(&cookie)).await.status, 303);

    // It waits; after three reports that show another channel the page says it was not done —
    // and it is still named.
    h.report(&on(2, "demo")).await;
    h.report(&on(3, "demo")).await;
    assert_eq!(line(&h, &cookie).await, "Канал: demo → pilot (очікує)");
    assert_eq!(wish(&h.report(&on(4, "demo")).await), some("pilot"));
    assert_eq!(
        line(&h, &cookie).await,
        "Канал: demo → pilot (не виконано)"
    );

    // The gateway's own refusal is said at once, escaped; another's, or of another channel, is
    // not this wish's.
    assert_eq!(h.post_form(&path, &form, Some(&cookie)).await.status, 303);
    let mut r = on(5, "demo");
    let refused = c::ChannelRefused {
        channel: "pilot".into(),
        by: "cli".into(),
        code: "NOT_PROVEN".into(),
        why: Some("<404>".into()),
        at: "2026-12-14T07:59:00Z".into(),
    };
    r.updates.as_mut().unwrap().channel_refused = Some(refused.clone());
    h.report(&r).await;
    assert_eq!(line(&h, &cookie).await, "Канал: demo → pilot (очікує)");
    r.seq = 6;
    r.updates.as_mut().unwrap().channel_refused = Some(c::ChannelRefused {
        by: "collector".into(),
        ..refused
    });
    assert_eq!(wish(&h.report(&r).await), some("pilot"));
    assert_eq!(
        line(&h, &cookie).await,
        "Канал: demo → pilot (не виконано: на каналі немає перевіреного випуску (&lt;404&gt;))"
    );

    // Done: the line shows the channel, the next one says who chose it and what the check showed.
    let mut r = on(7, "pilot");
    let u = r.updates.as_mut().unwrap();
    u.channel_set_by = Some("collector".into());
    u.channel_set_at = Some("2026-12-14T08:00:00Z".into());
    u.last_check = Some("staged".into());
    h.report(&r).await;
    assert_eq!(line(&h, &cookie).await, "Канал: pilot");
    let body = h.get(&format!("/install/{ID}"), Some(&cookie)).await.body;
    assert!(
        body.contains(
            "За останнім звітом: канал вибрано за бажанням звідси, 2026-12-14T08:00:00Z; \
             остання перевірка: нову версію завантажено</p>"
        ),
        "{body}"
    );

    // Taken back by the form.
    let form = format!("csrf={csrf}&channel=demo&act=set");
    assert_eq!(h.post_form(&path, &form, Some(&cookie)).await.status, 303);
    assert_eq!(line(&h, &cookie).await, "Канал: pilot → demo (очікує)");
    let form = format!("csrf={csrf}&act=clear");
    assert_eq!(h.post_form(&path, &form, Some(&cookie)).await.status, 303);
    assert_eq!(line(&h, &cookie).await, "Канал: pilot");
    assert_eq!(wish(&h.pulse(&pulse(ID, 1, None)).await), None);
}

/// The commands, run as the developer runs them beside a serving collector.
#[tokio::test]
async fn the_commands_wish_for_one_or_all_and_take_it_back() {
    let h = harness("").await;
    h.report(&on(1, "demo")).await;
    other(&h, 1, "demo").await;
    let config = h.dir.path().join("collector.toml");
    std::fs::write(
        &config,
        format!("database = {:?}\n", h.st.cfg.database.display().to_string()),
    )
    .unwrap();
    let run = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_prro-collector"))
            .arg(args[0])
            .arg("--config")
            .arg(&config)
            .args(&args[1..])
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    };
    let ok = |n: u32| (true, format!("ok, installations: {n}\n"));
    let set = ["set-channel", "--channel", "pilot"];

    assert_eq!(run(&[&set[..], &["--install-id", ID]].concat()), ok(1));
    assert_eq!(h.count(WAITING).await, 1);
    assert_eq!(run(&[&set[..], &["--all"]].concat()), ok(2));
    assert_eq!(h.count(WAITING).await, 2);
    // Refused: neither or both of the targets, an unknown id, not a channel's name.
    for args in [
        set.to_vec(),
        [&set[..], &["--all", "--install-id", ID]].concat(),
        [&set[..], &["--install-id", "01234567"]].concat(),
        vec!["set-channel", "--all", "--channel", "Pilot"],
        vec!["set-channel", "--all"],
        vec!["clear-channel"],
    ] {
        assert!(!run(&args).0, "{args:?}");
    }
    assert_eq!(h.count(WAITING).await, 2, "and nothing changed");
    assert_eq!(run(&["clear-channel", "--install-id", ID]), ok(1));
    assert_eq!(run(&["clear-channel", "--all"]), ok(1));
    assert_eq!(h.count(WAITING).await, 0);
    assert!(
        !run(&["clear-channel", "--all"]).0,
        "nothing left to take back"
    );
}
