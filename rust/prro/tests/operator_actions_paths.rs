//! Slice D — the ledger-changing operator actions have ONE implementation and three entries:
//! the command line with the service stopped, the command line through the running service's
//! control channel, and the admin page's "Обслуговування" buttons. Each entry must make the SAME
//! ledger change and write the SAME audit row (only its actor differs: none for the command
//! line, `admin_ui` for the page); the command line prints the same through the channel as by
//! itself. While the service holds a register's write lease, an action waits for it. The page's
//! buttons refuse without a session / with a bad CSRF token / from a foreign origin, and their
//! first POST only shows what will happen.

mod admin_ui_common;
mod operator_actions_common;

use std::time::Duration;

use admin_ui_common::{get, post, post_with, send};
use operator_actions_common::*;
use prro::operator_actions::{run_command, ActionReport, ActionRequest, Entry};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Path3 {
    /// `prro admin …` with the service stopped.
    CommandLine,
    /// `prro admin …` while the service runs (its control channel).
    Channel,
    /// The admin page's button (confirmed).
    Page,
}

const PATHS: [Path3; 3] = [Path3::CommandLine, Path3::Channel, Path3::Page];

/// What one entry did.
struct Done {
    report: Option<ActionReport>,
    page_status: Option<u16>,
    page_body: String,
    mode: String,
    doc_state: Option<String>,
    /// The register's offline sessions, in any state.
    offline_sessions: i64,
    /// The action's own audit rows: (severity, actor, payload without per-run ids).
    action_rows: Vec<(String, Option<String>, Value)>,
    /// The `OPERATOR_ACTION` rows: (actor, payload).
    calls: Vec<(Option<String>, Value)>,
}

fn strip_ids(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.remove("offline_session_id");
    }
    v
}

/// A "not accepted" ruling on [`seed_pending`]'s document — the register's first — is true: the tax
/// service, asked before the ruling, holds no document of the register.
async fn a_ruling_is_true(stand: &mut Stand) {
    add_test_cashier(stand);
    stand.answered_by(vec![latest_check("", b"")]).await;
}

/// Run `request` through `path` on a fresh stand prepared by `prepare`; `form` is what the
/// page's confirmed POST carries (CSRF and `confirm` added here); `with_doc` — a ruling.
async fn run(
    path: Path3,
    prepare: fn(&sqlx::SqlitePool) -> futures::future::BoxFuture<'_, ()>,
    request: ActionRequest,
    form: &[(&str, &str)],
    event: &str,
    with_doc: bool,
) -> Done {
    let mut stand = stand(true).await;
    if with_doc {
        a_ruling_is_true(&mut stand).await;
    }
    prepare(&stand.pool).await;
    let mut done = Done {
        report: None,
        page_status: None,
        page_body: String::new(),
        mode: String::new(),
        doc_state: None,
        offline_sessions: 0,
        action_rows: Vec::new(),
        calls: Vec::new(),
    };
    match path {
        Path3::CommandLine => {
            done.report = Some(run_command(&stand.config_path, request.clone(), None).await);
        }
        Path3::Channel => {
            let service = Service::start(&stand, true).await;
            done.report = Some(run_command(&stand.config_path, request.clone(), None).await);
            service.stop().await;
        }
        Path3::Page => {
            let service = Service::start(&stand, false).await;
            let router = service.admin_router();
            let (cookie, csrf) = sign_in(&router).await;
            let mut fields: Vec<(&str, &str)> = form.to_vec();
            fields.push(("csrf", &csrf));
            fields.push(("confirm", "1"));
            let r = send(
                &router,
                post(
                    &format!("/kasa/{FN}/obsluhovuvannia/{}", request.command()),
                    Some(&cookie),
                    &fields,
                ),
            )
            .await;
            done.page_status = Some(r.status.as_u16());
            done.page_body = r.body;
            service.stop().await;
        }
    }
    done.mode = mode(&stand.pool).await;
    done.offline_sessions =
        sqlx::query_scalar("SELECT COUNT(*) FROM offline_sessions WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(&stand.pool)
            .await
            .unwrap();
    if with_doc {
        done.doc_state = Some(doc_state(&stand.pool).await);
    }
    done.action_rows = rows(&stand.pool, event)
        .await
        .into_iter()
        .map(|(sev, actor, p)| (sev, actor, strip_ids(serde_json::from_str(&p).unwrap())))
        .collect();
    done.calls = rows(&stand.pool, "OPERATOR_ACTION")
        .await
        .into_iter()
        .map(|(_, actor, p)| (actor, serde_json::from_str(&p).unwrap()))
        .collect();
    done
}

/// All three entries: the same change, the same row, the same printout.
async fn three_ways(
    prepare: fn(&sqlx::SqlitePool) -> futures::future::BoxFuture<'_, ()>,
    request: ActionRequest,
    form: &[(&str, &str)],
    event: &str,
    with_doc: bool,
) -> Vec<Done> {
    let mut all = Vec::new();
    for path in PATHS {
        all.push(run(path, prepare, request.clone(), form, event, with_doc).await);
    }
    let [cli, channel, page] = [&all[0], &all[1], &all[2]];
    let cli_report = cli.report.as_ref().unwrap();
    assert_eq!(cli_report.exit_code, 0, "{cli_report:?}");
    assert_eq!(
        masked(channel.report.as_ref().unwrap()),
        masked(cli_report),
        "the channel prints what the command prints by itself"
    );
    assert_eq!(page.page_status, Some(200), "{}", page.page_body);
    for d in &all {
        assert_eq!(d.mode, cli.mode, "same node mode after");
        assert_eq!(d.doc_state, cli.doc_state, "same document state after");
        assert_eq!(
            d.action_rows.len(),
            1,
            "one action row: {:?}",
            d.action_rows
        );
        assert_eq!(d.action_rows[0].0, cli.action_rows[0].0, "same severity");
        assert_eq!(d.action_rows[0].2, cli.action_rows[0].2, "same payload");
    }
    assert_eq!(cli.action_rows[0].1, None, "the command line's actor");
    assert_eq!(
        channel.action_rows[0].1, None,
        "the channel keeps the command line's actor"
    );
    assert_eq!(page.action_rows[0].1.as_deref(), Some("admin_ui"));
    // Who asked inside the service is recorded; the stopped command line records nothing extra.
    assert!(cli.calls.is_empty(), "{:?}", cli.calls);
    assert_eq!(channel.calls.len(), 1);
    assert_eq!(channel.calls[0].0, None);
    assert_eq!(channel.calls[0].1["via"], "control_channel");
    assert_eq!(channel.calls[0].1["exit_code"], 0);
    assert_eq!(page.calls.len(), 1);
    assert_eq!(page.calls[0].0.as_deref(), Some("admin_ui"));
    assert_eq!(page.calls[0].1["via"], "admin_ui");
    all
}

fn stop_mode(pool: &sqlx::SqlitePool) -> futures::future::BoxFuture<'_, ()> {
    Box::pin(set_mode(pool, "STOP_MODE"))
}
fn online(_pool: &sqlx::SqlitePool) -> futures::future::BoxFuture<'_, ()> {
    Box::pin(async {})
}
/// ONLINE, with an offline code the session's BEGIN can take (one the tax service issued):
/// the operator's go-offline needs one.
fn online_with_a_code(pool: &sqlx::SqlitePool) -> futures::future::BoxFuture<'_, ()> {
    Box::pin(async move {
        prro::admin::seed_dps_offline_codes(pool, FN, &["PATHS-CODE-1".to_string()])
            .await
            .expect("seed a code");
    })
}
fn offline(pool: &sqlx::SqlitePool) -> futures::future::BoxFuture<'_, ()> {
    Box::pin(set_mode(pool, "OFFLINE"))
}
fn pending(pool: &sqlx::SqlitePool) -> futures::future::BoxFuture<'_, ()> {
    Box::pin(seed_pending(pool))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_stop_mode_three_ways() {
    let all = three_ways(
        stop_mode,
        ActionRequest::ResetStopMode {
            fiscal_number: FN.into(),
            reason: "network restored".into(),
        },
        &[("reason", "network restored")],
        "ADMIN_STOP_MODE_RESET",
        false,
    )
    .await;
    assert_eq!(all[0].mode, "ONLINE");
    assert_eq!(
        all[0].report.as_ref().unwrap().stdout,
        vec![format!(
            "ADMIN_STOP_MODE_RESET OK fiscal_number={FN} mode_after=ONLINE docs_reset_count=0"
        )]
    );
    assert!(
        all[2].page_body.contains("Стоп знято"),
        "{}",
        all[2].page_body
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn go_offline_three_ways() {
    let all = three_ways(
        online_with_a_code,
        ActionRequest::GoOffline {
            fiscal_number: FN.into(),
            reason: "provider outage".into(),
            for_s: 7_200,
        },
        &[("reason", "provider outage")],
        "ADMIN_GO_OFFLINE",
        false,
    )
    .await;
    assert_eq!(all[0].mode, "OFFLINE");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn go_online_three_ways() {
    let all = three_ways(
        offline,
        ActionRequest::GoOnline {
            fiscal_number: FN.into(),
            reason: "provider back".into(),
        },
        &[("reason", "provider back")],
        "ADMIN_GO_ONLINE",
        false,
    )
    .await;
    assert_eq!(all[0].mode, "GOING_ONLINE");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_ruling_not_accepted_three_ways() {
    let all = three_ways(
        pending,
        ActionRequest::ResolveOperatorPending {
            fiscal_number: FN.into(),
            reservation_id: RES_HEX.into(),
            resolution: "not-accepted".into(),
            accepted_fiscal_number: None,
            mac_seed: None,
        },
        &[("reservation_id", RES_HEX), ("resolution", "not-accepted")],
        "OPERATOR_COMPLETION",
        true,
    )
    .await;
    assert_eq!(all[0].mode, "ONLINE");
    assert_eq!(
        all[0].doc_state.as_deref(),
        Some("REQUIRES_MANUAL_RECONCILIATION")
    );
}

/// A refusal is the same refusal everywhere, and changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_is_the_same_on_every_path() {
    let request = ActionRequest::ResetStopMode {
        fiscal_number: FN.into(),
        reason: "nothing to reset".into(),
    };
    let mut reports = Vec::new();
    for path in PATHS {
        let d = run(
            path,
            online,
            request.clone(),
            &[("reason", "nothing to reset")],
            "ADMIN_STOP_MODE_RESET",
            false,
        )
        .await;
        assert_eq!(d.mode, "ONLINE");
        assert!(d.action_rows.is_empty());
        if path == Path3::Page {
            assert_eq!(d.page_status, Some(409));
            assert!(d.page_body.contains("Каса не в стопі"), "{}", d.page_body);
            assert!(
                d.page_body.contains("is not in STOP_MODE"),
                "the command's own sentence is shown: {}",
                d.page_body
            );
        } else {
            reports.push(d.report.unwrap());
        }
    }
    assert_eq!(reports[0].exit_code, 64);
    assert_eq!(reports[0], reports[1]);
}

/// The operator's go-offline with no offline code the session's BEGIN could take: refused alike
/// on every path — the same code and sentence, nothing changed (no mode change, no session, no
/// `ADMIN_GO_OFFLINE` row) — the mirror of `go_offline_three_ways`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn go_offline_without_a_code_is_refused_alike_on_every_path() {
    let request = ActionRequest::GoOffline {
        fiscal_number: FN.into(),
        reason: "provider outage".into(),
        for_s: 7_200,
    };
    let mut reports = Vec::new();
    for path in PATHS {
        let d = run(
            path,
            online,
            request.clone(),
            &[("reason", "provider outage")],
            "ADMIN_GO_OFFLINE",
            false,
        )
        .await;
        assert_eq!(
            (d.mode.as_str(), d.offline_sessions, d.action_rows.len()),
            ("ONLINE", 0, 0),
            "{path:?}: nothing changed"
        );
        if path == Path3::Page {
            assert_eq!(d.page_status, Some(409), "{}", d.page_body);
            assert!(
                d.page_body.contains("У каси немає офлайн-кодів"),
                "{}",
                d.page_body
            );
            assert!(
                d.page_body
                    .contains("go-offline refused (NO_OFFLINE_CODES)"),
                "the command's own sentence is shown: {}",
                d.page_body
            );
        } else {
            reports.push(d.report.unwrap());
        }
    }
    assert_eq!(reports[0].exit_code, 64, "{:?}", reports[0]);
    assert!(
        reports[0].stderr[0].contains("go-offline refused (NO_OFFLINE_CODES)"),
        "{:?}",
        reports[0]
    );
    assert_eq!(
        reports[0], reports[1],
        "the channel answers what the command says by itself"
    );
}

/// While the service holds the register's write lease (a sale in flight), an action waits for
/// it — it never writes beside another writer of the same register.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_action_waits_for_the_registers_write_lease() {
    let stand = stand(true).await;
    set_mode(&stand.pool, "STOP_MODE").await;
    let service = Service::start(&stand, false).await;
    let lease = service.app.acquire_fn_gate(FN).await;
    let runner = service.runner.clone();
    let action = ActionRequest::ResetStopMode {
        fiscal_number: FN.into(),
        reason: "network restored".into(),
    }
    .parse()
    .unwrap();
    let task =
        tokio::spawn(async move { runner.run_in_service(action, Entry::ControlChannel).await });
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!task.is_finished(), "the action must wait for the lease");
    assert_eq!(mode(&stand.pool).await, "STOP_MODE", "nothing written yet");
    drop(lease);
    let outcome = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("finishes once the lease is free")
        .unwrap();
    assert!(outcome.is_ok(), "{outcome:?}");
    assert_eq!(mode(&stand.pool).await, "ONLINE");
    service.stop().await;
}

/// The page: the maintenance page shows the state and the held document; a button's first POST
/// shows what will happen and changes nothing; without a session, with a bad token, from a
/// foreign origin — refused, nothing changed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_buttons_are_guarded_and_confirmed() {
    let mut stand = stand(true).await;
    a_ruling_is_true(&mut stand).await;
    seed_pending(&stand.pool).await;
    let service = Service::start(&stand, false).await;
    let router = service.admin_router();
    let (cookie, csrf) = sign_in(&router).await;
    let path = format!("/kasa/{FN}/obsluhovuvannia/resolve-operator-pending");
    let form = |csrf: &str| -> Vec<(String, String)> {
        vec![
            ("csrf".into(), csrf.into()),
            ("reservation_id".into(), RES_HEX.into()),
            ("resolution".into(), "not-accepted".into()),
            ("confirm".into(), "1".into()),
        ]
    };
    let as_ref = |v: &Vec<(String, String)>| -> Vec<(String, String)> { v.clone() };

    // The page shows the state and the held document with its local number and sum.
    let page = send(
        &router,
        get(&format!("/kasa/{FN}/obsluhovuvannia"), Some(&cookie)),
    )
    .await;
    assert_eq!(page.status.as_u16(), 200, "{}", page.body);
    assert!(
        page.body.contains("стоп — потрібна людина"),
        "{}",
        page.body
    );
    assert!(
        page.body.contains(&format!("№ {HELD_LND}")),
        "{}",
        page.body
    );
    assert!(page.body.contains("150,00"), "the sum: {}", page.body);
    assert!(page.body.contains("Не прийнято ДПС"), "{}", page.body);
    // The register page links to it.
    let reg = send(&router, get(&format!("/kasa/{FN}"), Some(&cookie))).await;
    assert!(reg.body.contains("Обслуговування"), "{}", reg.body);

    let unchanged = |what: &'static str| {
        let pool = stand.pool.clone();
        async move {
            assert_eq!(mode(&pool).await, "STOP_MODE", "{what}: mode unchanged");
            assert_eq!(
                doc_state(&pool).await,
                "SENDING",
                "{what}: document unchanged"
            );
            assert!(
                rows(&pool, "OPERATOR_COMPLETION").await.is_empty(),
                "{what}: no completion"
            );
            assert!(
                rows(&pool, "OPERATOR_ACTION").await.is_empty(),
                "{what}: nothing run"
            );
        }
    };

    // No session.
    let f = as_ref(&form(&csrf));
    let r = send(&router, post(&path, None, &pairs(&f))).await;
    assert_eq!(r.status.as_u16(), 303, "to the sign-in page");
    unchanged("no session").await;
    // A bad CSRF token.
    let f = as_ref(&form("not-the-token"));
    let r = send(&router, post(&path, Some(&cookie), &pairs(&f))).await;
    assert_eq!(r.status.as_u16(), 403);
    unchanged("bad csrf").await;
    // A foreign origin.
    let f = as_ref(&form(&csrf));
    let r = send(
        &router,
        post_with(
            &path,
            Some(&cookie),
            &pairs(&f),
            Some("http://evil.example"),
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 403);
    unchanged("foreign origin").await;
    // The first POST (no `confirm`): what will happen, nothing done.
    let f: Vec<(String, String)> = form(&csrf)
        .into_iter()
        .filter(|(k, _)| k != "confirm")
        .collect();
    let r = send(&router, post(&path, Some(&cookie), &pairs(&f))).await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    assert!(r.body.contains("підтвердження"), "{}", r.body);
    assert!(r.body.contains("НЕ прийнятий ДПС"), "{}", r.body);
    assert!(r.body.contains("Так, виконати"), "{}", r.body);
    assert!(
        r.body.contains("name=\"confirm\" value=\"1\""),
        "{}",
        r.body
    );
    unchanged("confirmation page").await;
    // Confirmed: done.
    let f = as_ref(&form(&csrf));
    let r = send(&router, post(&path, Some(&cookie), &pairs(&f))).await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    assert!(r.body.contains("Рішення записано"), "{}", r.body);
    assert_eq!(
        doc_state(&stand.pool).await,
        "REQUIRES_MANUAL_RECONCILIATION"
    );
    service.stop().await;
}

fn pairs(v: &[(String, String)]) -> Vec<(&str, &str)> {
    v.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect()
}

/// A report with the per-run offline session id masked (a fresh id each run).
fn masked(r: &ActionReport) -> ActionReport {
    let mask = |line: &String| match line.find("offline_session_id=") {
        Some(at) => {
            let start = at + "offline_session_id=".len();
            let end = line[start..]
                .find(' ')
                .map(|e| start + e)
                .unwrap_or(line.len());
            format!("{}<id>{}", &line[..start], &line[end..])
        }
        None => line.clone(),
    };
    ActionReport {
        exit_code: r.exit_code,
        stdout: r.stdout.iter().map(mask).collect(),
        stderr: r.stderr.iter().map(mask).collect(),
    }
}
