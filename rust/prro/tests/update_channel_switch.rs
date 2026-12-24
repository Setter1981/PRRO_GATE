//! The switch of the update channel (`update::channel`), through its three entrances — the
//! collector's answer to a report, the command line, the admin page — against a local stub update
//! source and a local stub collector, never a real server: the channel is verified before anything
//! is stored; what was staged from the old channel is not installed any more; the switch holds
//! over a restart until a person, another wish or another address in the config changes it; the
//! config's list binds the collector; "updates off" and "only by the button" stand; and the
//! reports say all of it.

mod admin_ui_common;
mod admin_ui_write_common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use admin_ui_common::{get, post, send, visible_text, BOUND};
use admin_ui_write_common::{config_toml, ok_page, sign_in, NoNetwork};
use axum::http::StatusCode;
use chrono::{DateTime, Duration, Utc};
use prro::admin_ui::{self, AdminSettings, AdminUiState};
use prro::config::{AppConfig, UpdatesCfg};
use prro::services::time_budget::SystemClock;
use prro::telemetry::runner::{Did, Runner};
use prro::telemetry::{consent, queue, TelemetryHandle};
use prro::update::apply::Layout;
use prro::update::auto_install::{self, AutoInstall};
use prro::update::controller::{
    answer, run_command, QuietProbe, UpdateController, UpdateRequest, WAITS_FOR_OPERATOR,
};
use prro::update::decision::Snapshot;
use prro::update::manifest::{
    generate_key_pair, manifest_for_package, sign_manifest, ReleaseFacts, TrustRoot,
};
use prro::update::state::{self, Phase, UpdateState, STATE_SCHEMA_VERSION};
use prro::update::{pending, Trust, Urgency};
use prro_telemetry_contract as c;
use sqlx::SqlitePool;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// An answer that wishes nothing.
const PLAIN: &str = r#"{"latest_version":null,"notice":null}"#;

fn wishes(channel: &str) -> String {
    format!(r#"{{"latest_version":null,"notice":null,"update_channel":"{channel}"}}"#)
}

/// The stub collector's answer to every report, or to every pulse.
struct Answer(Arc<Mutex<String>>);

impl Respond for Answer {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_string(self.0.lock().unwrap().clone())
    }
}

/// The release key and the second one, and a stranger's.
fn keys() -> &'static [(Vec<u8>, [u8; 32]); 3] {
    static KEYS: std::sync::OnceLock<[(Vec<u8>, [u8; 32]); 3]> = std::sync::OnceLock::new();
    KEYS.get_or_init(|| std::array::from_fn(|_| generate_key_pair().unwrap()))
}

struct Quiet;

#[async_trait::async_trait]
impl QuietProbe for Quiet {
    async fn snapshot(&self) -> anyhow::Result<Snapshot> {
        Ok(Snapshot::default())
    }
}

/// A gateway of version 0.0.1 with consent on, its report loop's clocks moved by hand, its update
/// source and its collector.
struct Rig {
    dir: tempfile::TempDir,
    cfg: AppConfig,
    updates_cfg: UpdatesCfg,
    main: SqlitePool,
    source: MockServer,
    _collector: MockServer,
    /// The answer to a report; a pulse's is [`PLAIN`] unless a test says otherwise.
    says: Arc<Mutex<String>>,
    says_to_pulses: Arc<Mutex<String>>,
    updates: Arc<UpdateController>,
    handle: TelemetryHandle,
    runner: Runner,
    t0: DateTime<Utc>,
    mono: Arc<AtomicU64>,
}

impl Rig {
    /// The channel `demo` in the config, with 0.2.0 on it.
    async fn new(change: impl FnOnce(&mut UpdatesCfg)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let source = MockServer::start().await;
        let collector = MockServer::start().await;
        let says = Arc::new(Mutex::new(PLAIN.to_string()));
        let says_to_pulses = Arc::new(Mutex::new(PLAIN.to_string()));
        for (path, answer) in [(c::REPORTS_PATH, &says), (c::PULSE_PATH, &says_to_pulses)] {
            Mock::given(method("POST"))
                .and(wiremock::matchers::path(path))
                .respond_with(Answer(answer.clone()))
                .mount(&collector)
                .await;
        }
        let cfg = AppConfig::from_toml(&format!(
            "{}\n[telemetry]\nurl = \"{}\"\npulse_seconds = 3600\n",
            config_toml(dir.path()),
            collector.uri()
        ))
        .unwrap();
        let main = prro::db::open_pool(&cfg.database.db_path).await.unwrap();
        prro::db::open_secure_pool(&cfg.database.secure_db_path)
            .await
            .unwrap();
        let mut updates_cfg = UpdatesCfg {
            enabled: true,
            manifest_url: Some(format!("{}/channels/demo/t/manifest.json", source.uri())),
            ..UpdatesCfg::default()
        };
        change(&mut updates_cfg);
        let t0 = Utc::now();
        let handle = TelemetryHandle::new(&cfg, Arc::new(tokio::sync::Notify::new()), t0);
        consent::set_level(&main, 1, true, &handle.queue_dir, "test")
            .await
            .unwrap();
        let updates = controller(dir.path(), &cfg, &updates_cfg, &main);
        let mono = Arc::new(AtomicU64::new(0));
        let runner = runner(&main, &handle, &mono, &updates);
        let rig = Self {
            dir,
            cfg,
            updates_cfg,
            main,
            source,
            _collector: collector,
            says,
            says_to_pulses,
            updates,
            handle,
            runner,
            t0,
            mono,
        };
        rig.publish("demo", "0.2.0").await;
        rig
    }

    /// The gateway starts again, over what is on disk, with `updates_cfg` as it is now.
    fn start_again(&mut self) {
        self.updates = controller(self.dir.path(), &self.cfg, &self.updates_cfg, &self.main);
        self.runner = runner(&self.main, &self.handle, &self.mono, &self.updates);
    }

    /// Would this start install what is staged? (Asked of a controller of its own.)
    async fn a_start_installs(&self) -> Option<String> {
        let c = controller(self.dir.path(), &self.cfg, &self.updates_cfg, &self.main);
        c.take_up_channel(&self.main).await;
        c.allow_install_at_start(true);
        let asked = c.install_at_start(&self.main).await;
        let taken = c.take_install_request();
        assert_eq!(asked, taken.is_some());
        taken.map(|s| s.release.version.to_string())
    }

    async fn publish(&self, channel: &str, version: &str) {
        self.publish_signed_by(channel, version, &keys()[0].0).await;
    }

    async fn publish_signed_by(&self, channel: &str, version: &str, key: &[u8]) {
        let body = format!("package {version} of {channel}");
        let file = self.dir.path().join("pkg");
        std::fs::write(&file, &body).unwrap();
        let manifest = manifest_for_package(
            &file,
            &ReleaseFacts {
                version: version.parse().unwrap(),
                urgency: Urgency::Urgent,
                package_url: "pkg".into(),
                target: "t".into(),
                min_from_version: None,
                notes: String::new(),
                issued_at: "2026-12-11T00:00:00Z".into(),
            },
        )
        .unwrap();
        let bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        for (name, body) in [
            ("manifest.json", bytes.clone()),
            (
                "manifest.json.sig",
                sign_manifest(key, &bytes).unwrap().into_bytes(),
            ),
            (
                "manifest.json.sig2",
                sign_manifest(&keys()[1].0, &bytes).unwrap().into_bytes(),
            ),
            ("pkg", body.into_bytes()),
        ] {
            Mock::given(method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/channels/{channel}/t/{name}"
                )))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
                .mount(&self.source)
                .await;
        }
    }

    /// What was asked of the update source below `/channels/<channel>/`.
    async fn asked_of(&self, channel: &str) -> Vec<String> {
        let below = format!("/channels/{channel}/t/");
        let all = self.source.received_requests().await.unwrap();
        all.iter()
            .filter_map(|r| r.url.path().strip_prefix(&below).map(str::to_string))
            .collect()
    }

    fn collector_answers(&self, answer: &str) {
        *self.says.lock().unwrap() = answer.into();
    }

    /// One look of the report loop `s` seconds after the first.
    async fn at(&mut self, s: u64) -> Did {
        self.mono.store(s, Ordering::SeqCst);
        let now = self.t0 + Duration::seconds(s as i64);
        self.runner.tick_at(now).await.unwrap()
    }

    /// What the report made and delivered `s` seconds after the first says of the updates.
    async fn report_at(&mut self, s: u64) -> c::Updates {
        let did = self.at(s).await;
        assert!(did.queued, "no report at {s} s");
        let json = queue::last_sent(&self.handle.queue_dir).expect("delivered");
        serde_json::from_slice::<c::Report>(&json)
            .unwrap()
            .updates
            .expect("a report says its updates")
    }

    /// The channel in force and who chose it.
    async fn channel(&self) -> (String, Option<String>) {
        let now = self.updates.channel(&self.main).await.unwrap();
        let name = now.name.unwrap();
        assert_eq!(
            now.address.unwrap(),
            self.updates_cfg
                .manifest_url
                .clone()
                .unwrap()
                .replace("/demo/", &format!("/{name}/")),
            "only the channel's segment of the address differs"
        );
        (name, now.set.map(|(via, _)| via))
    }

    async fn audited(&self, event: &str) -> Vec<(String, serde_json::Value)> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT actor, event_payload_json FROM audit_log WHERE event_type = ? \
             ORDER BY audit_id",
        )
        .bind(event)
        .fetch_all(&self.main)
        .await
        .unwrap();
        rows.into_iter()
            .map(|(who, p)| (who, serde_json::from_str(&p).unwrap()))
            .collect()
    }

    async fn switches(&self) -> Vec<(String, serde_json::Value)> {
        self.audited("UPDATE_CHANNEL_SET").await
    }

    async fn refusals(&self) -> Vec<(String, serde_json::Value)> {
        self.audited("UPDATE_CHANNEL_REFUSED").await
    }

    async fn command(&self, body: &str) -> prro::operator_actions::ActionReport {
        let request = UpdateRequest::from_body(body.as_bytes()).expect("a command");
        answer(&self.updates, request).await
    }
}

fn controller(
    dir: &std::path::Path,
    cfg: &AppConfig,
    updates: &UpdatesCfg,
    main: &SqlitePool,
) -> Arc<UpdateController> {
    let [a, b, other] = keys();
    let c = UpdateController::new(
        updates.clone(),
        Layout {
            exe: dir.join("prro"),
            staging_dir: dir.join("staging"),
            db_path: cfg.database.db_path.clone(),
            secure_db_path: cfg.database.secure_db_path.clone(),
        },
        Trust::for_test(vec![a.1], "0.0.1".parse().unwrap(), "t")
            .with_root(TrustRoot::rehearsal(vec![a.1, b.1, other.1])),
        dir.join("prro.toml"),
    );
    c.attach(Arc::new(Quiet), main.clone());
    c
}

fn runner(
    main: &SqlitePool,
    handle: &TelemetryHandle,
    mono: &Arc<AtomicU64>,
    updates: &Arc<UpdateController>,
) -> Runner {
    let (base, mono) = (Instant::now(), mono.clone());
    Runner::new(main.clone(), handle.clone())
        .with_monotonic(Arc::new(move || {
            base + std::time::Duration::from_secs(mono.load(Ordering::SeqCst))
        }))
        .with_updates(Some(updates.clone()))
}

fn by(who: &str) -> Option<String> {
    Some(who.to_string())
}

/// The collector's wish is taken up with its answer, recorded as the collector's, said by a report
/// half a minute later — and once: a person who moves the channel on is not overruled by the wish
/// repeated, a wish withdrawn and made anew counts again.
#[tokio::test(flavor = "multi_thread")]
async fn the_collectors_wish_switches_the_channel_once_and_the_reports_say_it() {
    let mut r = Rig::new(|_| {}).await;
    r.publish("pilot", "0.3.0").await;
    r.collector_answers(&wishes("pilot"));
    let said = r.report_at(0).await;
    assert_eq!(
        said,
        c::Updates {
            enabled: true,
            channel: Some("demo".into()),
            only_by_button: Some(false),
            ..c::Updates::default()
        },
        "the config file's own channel, nothing looked at yet, nothing waits or was installed"
    );
    assert_eq!(r.channel().await, ("pilot".into(), by("collector")));
    assert_eq!(
        r.switches().await,
        [(
            "collector".to_string(),
            serde_json::json!({"from": "demo", "to": "pilot", "via": "collector"})
        )]
    );
    assert_eq!(
        r.asked_of("pilot").await,
        ["manifest.json", "manifest.json.sig", "manifest.json.sig2"],
        "verified first; the package is the ordinary check's to fetch"
    );
    assert_eq!(
        r.updates.check().await.unwrap(),
        "0.3.0 (urgent) is downloaded, verified and staged"
    );

    let said = r.report_at(30).await;
    assert_eq!(
        (said.channel.as_deref(), said.channel_set_by.as_deref()),
        (Some("pilot"), Some("collector"))
    );
    assert!(said.channel_set_at.is_some() && said.last_check_at.is_some());
    assert_eq!(said.last_check.as_deref(), Some("staged"));
    assert_eq!(said.channel_refused, None);
    assert_eq!(
        r.switches().await.len(),
        1,
        "the wish repeated does nothing"
    );

    // A person at the PC moves on; the same wish, still repeated, does not take it back.
    r.updates.set_channel("demo", "cli").await.unwrap();
    assert_eq!(r.report_at(930).await.channel_set_by, by("cli"));
    assert_eq!(r.channel().await, ("demo".into(), by("cli")));
    // Withdrawn, then wished anew: another wish.
    r.collector_answers(PLAIN);
    r.report_at(1_830).await;
    r.collector_answers(&wishes("pilot"));
    r.report_at(2_730).await;
    assert_eq!(r.channel().await, ("pilot".into(), by("collector")));
    assert_eq!(r.switches().await.len(), 3);
}

/// A pulse's answer carries the wish too: it is taken up there, and the report made next says it.
#[tokio::test(flavor = "multi_thread")]
async fn a_wish_in_a_pulses_answer_is_taken_up_as_well() {
    let mut r = Rig::new(|_| {}).await;
    r.publish("pilot", "0.3.0").await;
    *r.says_to_pulses.lock().unwrap() = wishes("pilot");
    r.collector_answers(&wishes("pilot"));
    let said = r.report_at(0).await;
    assert_eq!(
        (said.channel.as_deref(), said.channel_set_by.as_deref()),
        (Some("pilot"), Some("collector"))
    );
    assert!(!r.at(30).await.queued, "said already: no report soon");
    assert_eq!(r.switches().await.len(), 1);
}

/// A wish beside an answer about admission — to a pulse, to a card, to a queued report — is not
/// looked at, not even to be refused; the same wish in an ordinary answer is taken up.
#[tokio::test(flavor = "multi_thread")]
async fn a_wish_beside_an_answer_about_admission_is_not_taken_up() {
    let beside = |admission: &str| {
        format!(r#"{{"admission":"{admission}","update_channel":"pilot"}}"#)
    };
    let mut r = Rig::new(|_| {}).await;
    r.publish("pilot", "0.3.0").await;
    *r.says_to_pulses.lock().unwrap() = beside("waiting");
    // At 900 s the card is answered `admitted`, and so is the report sent after it.
    for (s, admission) in [(0, "waiting"), (900, "admitted")] {
        r.collector_answers(&beside(admission));
        let did = r.at(s).await;
        assert!(did.queued && did.delivered == 0, "{admission}: {did:?}");
    }
    assert_eq!(r.channel().await, ("demo".into(), None));
    assert_eq!((r.switches().await, r.refusals().await), (vec![], vec![]));
    assert_eq!(r.asked_of("pilot").await, [""; 0]);

    r.collector_answers(&wishes("pilot"));
    assert_eq!(r.at(960).await.delivered, 2);
    assert_eq!(r.channel().await, ("pilot".into(), by("collector")));
}

/// What the collector may not or cannot do changes nothing, is recorded ONCE however often the
/// wish is repeated, and goes with the next report; the list binds the collector, not a person.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_wish_changes_nothing_and_is_recorded_once() {
    let any = AppConfig::from_toml(&config_toml(std::path::Path::new("/nonexistent"))).unwrap();
    assert_eq!(any.updates.collector_channels, ["any"], "the default");
    for (list, wished, code) in [
        (vec!["beta".to_string()], "pilot", "NOT_ALLOWED"),
        (vec![], "pilot", "NOT_ALLOWED"),
        (vec!["any".to_string()], "../pilot", "BAD_NAME"),
        (vec!["any".to_string()], "absent", "NOT_PROVEN"),
        (vec!["any".to_string()], "foreign", "NOT_PROVEN"),
    ] {
        let mut r = Rig::new(|u| u.collector_channels = list).await;
        r.publish("pilot", "0.3.0").await;
        r.publish_signed_by("foreign", "0.3.0", &keys()[2].0).await;
        r.updates.check().await.unwrap();
        r.collector_answers(&wishes(wished));
        r.report_at(0).await;
        let refused = r.report_at(30).await;
        r.report_at(930).await;
        r.report_at(1_830).await;

        assert_eq!(r.channel().await, ("demo".into(), None), "{wished}");
        assert_eq!(r.switches().await, []);
        let rows = r.refusals().await;
        assert_eq!(rows.len(), 1, "{wished}: once per wish: {rows:?}");
        assert_eq!(rows[0].0, "collector");
        assert_eq!(rows[0].1["code"], code, "{rows:?}");
        let said = refused.channel_refused.expect("the next report says it");
        assert_eq!(
            (said.channel.as_str(), said.by.as_str(), said.code.as_str()),
            (wished, "collector", code)
        );
        assert_eq!(said.why.is_some(), code == "NOT_PROVEN", "{said:?}");
        assert_eq!(refused.channel.as_deref(), Some("demo"));
        assert_eq!(
            r.asked_of(wished).await.len(),
            match wished {
                "absent" => 1,
                "foreign" => 2,
                _ => 0,
            },
            "{wished}: the source is asked for a verdict once per check interval at most"
        );
        assert_eq!(
            r.a_start_installs().await.as_deref(),
            Some("0.2.0"),
            "{wished}: what was staged stays"
        );

        // Taken back: the reports say it no more. A person at this PC is not bound by the list.
        r.collector_answers(PLAIN);
        r.report_at(2_730).await;
        assert_eq!(r.report_at(3_630).await.channel_refused, None, "{wished}");
        r.updates.set_channel("pilot", "cli").await.unwrap();
        assert_eq!(r.channel().await, ("pilot".into(), by("cli")));
    }
}

/// A wish that meets an install already asked for is no refusal of the channel: nothing is
/// recorded, no report says it, and the wish repeated is carried out once the way is free.
#[tokio::test(flavor = "multi_thread")]
async fn a_wish_met_by_a_busy_updater_is_not_refused_but_carried_out_later() {
    let mut r = Rig::new(|_| {}).await;
    r.publish("pilot", "0.3.0").await;
    r.updates.check().await.unwrap();
    r.updates.install_by_operator("cli").await.unwrap();
    r.collector_answers(&wishes("pilot"));
    r.report_at(0).await;
    assert_eq!(
        r.asked_of("pilot").await.len(),
        3,
        "the wish was tried: the channel was verified"
    );
    assert_eq!(r.channel().await, ("demo".into(), None));
    assert_eq!(r.refusals().await, []);
    assert!(!r.at(30).await.queued, "there is nothing to say of it");
    assert_eq!(r.report_at(900).await.channel_refused, None);

    assert!(r.updates.take_install_request().is_some(), "asked for");
    r.report_at(1_800).await;
    assert_eq!(r.channel().await, ("pilot".into(), by("collector")));
    assert_eq!(r.refusals().await, []);
}

/// The wait after a refusal that cost a question to the update source is THAT wish's wait. The
/// collector that corrects itself — another channel wished half a minute later — is answered at
/// once with that channel's own answer, not held back for a check interval by the refused one.
#[tokio::test(flavor = "multi_thread")]
async fn another_wish_is_not_held_back_by_the_wait_of_a_refused_one() {
    let mut r = Rig::new(|_| {}).await;
    r.publish("pilot", "0.3.0").await;
    r.collector_answers(&wishes("absent"));
    r.report_at(0).await;
    let rows = r.refusals().await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["code"], "NOT_PROVEN", "a refusal that waits");
    assert_eq!(r.channel().await, ("demo".into(), None));

    r.collector_answers(&wishes("pilot"));
    let said = r.report_at(30).await;
    assert_eq!(
        said.channel_refused.map(|refused| refused.channel),
        Some("absent".to_string()),
        "this report still says the first wish's refusal"
    );
    assert_eq!(
        r.channel().await,
        ("pilot".into(), by("collector")),
        "the other wish was answered with this report's answer"
    );
    assert_eq!(r.switches().await.len(), 1);
    assert_eq!(r.refusals().await.len(), 1);
}

/// The reports say WHEN the channel was switched and when a request was refused: a moment, to the
/// second, between just before and just after.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_and_a_refusal_carry_their_moment() {
    let mut r = Rig::new(|_| {}).await;
    r.publish("pilot", "0.3.0").await;
    let from = Utc::now() - Duration::seconds(1);
    r.updates.set_channel("pilot", "cli").await.unwrap();
    r.updates.set_channel("absent", "cli").await.unwrap_err();
    let to = Utc::now();
    let said = r.report_at(0).await;
    for at in [
        said.channel_set_at.expect("switched"),
        said.channel_refused.expect("refused").at,
    ] {
        let moment = DateTime::parse_from_rfc3339(&at).unwrap_or_else(|e| panic!("{at:?}: {e}"));
        assert!(from < moment && moment <= to, "{from} < {at} <= {to}");
    }
}

/// `prro admin update status` with the service stopped names the channel in force as the running
/// one does: the switch from the database, else the config file's own.
#[tokio::test(flavor = "multi_thread")]
async fn the_status_of_a_stopped_service_names_the_channel() {
    let r = Rig::new(|_| {}).await;
    r.publish("pilot", "0.3.0").await;
    let file = r.dir.path().join("prro.toml");
    let address = r.updates_cfg.manifest_url.clone().unwrap();
    std::fs::write(
        &file,
        format!(
            "{}\n[updates]\nenabled = true\nmanifest_url = \"{address}\"\n",
            config_toml(r.dir.path())
        ),
    )
    .unwrap();
    let status = || run_command(&file, UpdateRequest::Status);
    let said = status().await;
    assert_eq!(said.exit_code, 0, "{said:?}");
    assert_eq!(
        said.stdout.last().unwrap(),
        "channel=demo (the config file's)"
    );
    r.updates.set_channel("pilot", "cli").await.unwrap();
    let said = status().await;
    assert_eq!(said.exit_code, 0, "{said:?}");
    assert!(
        said.stdout
            .last()
            .unwrap()
            .starts_with("channel=pilot (set by cli at "),
        "{said:?}"
    );
}

/// The channel is changed; that is all: nothing is downloaded with updates off, nothing is
/// installed by itself with "only by the button" on.
#[tokio::test(flavor = "multi_thread")]
async fn updates_off_and_only_by_the_button_stand() {
    let mut r = Rig::new(|u| u.enabled = false).await;
    r.publish("pilot", "0.3.0").await;
    r.collector_answers(&wishes("pilot"));
    r.report_at(0).await;
    assert_eq!(r.channel().await, ("pilot".into(), by("collector")));
    assert!(r.updates.check().await.is_err());
    let said = r.report_at(30).await;
    assert!(!said.enabled, "still off");
    assert_eq!(said.last_check, None);
    assert!(!r.asked_of("pilot").await.contains(&"pkg".to_string()));
    assert_eq!(r.a_start_installs().await, None);

    let mut r = Rig::new(|_| {}).await;
    r.publish("pilot", "0.3.0").await;
    auto_install::set(&r.main, AutoInstall::OnRequest, "test")
        .await
        .unwrap();
    r.collector_answers(&wishes("pilot"));
    // The loop runs: the switch makes it look at once (its own first look is 30 s after a start).
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let looping = r.updates.clone().spawn_loop(stopped);
    r.report_at(0).await;
    let began = Instant::now();
    while r.updates.status().last_result.as_deref() != Some(WAITS_FOR_OPERATOR) {
        assert!(
            began.elapsed().as_secs() < 25,
            "{:?}",
            r.updates.status().last_result
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        r.updates.staged().unwrap().release.version.to_string(),
        "0.3.0",
        "staged from the new channel, waiting for the person"
    );
    assert!(r.updates.take_install_request().is_none());
    assert_eq!(
        auto_install::mode(&r.main).await.unwrap(),
        AutoInstall::OnRequest
    );
    assert_eq!(r.a_start_installs().await, None);
    stop.send(true).unwrap();
    looping.await.unwrap().unwrap();
}

/// What was staged from the old channel is installed by nobody after the switch: not by the
/// operator, not by the next start. (Without the switch that start installs it.) The new channel
/// has nothing newer: the switch stands and goes nowhere back.
#[tokio::test(flavor = "multi_thread")]
async fn what_the_old_channel_staged_is_not_installed_after_the_switch() {
    let mut r = Rig::new(|_| {}).await;
    r.publish("stable", "0.0.1").await;
    r.updates.check().await.unwrap();
    assert!(r.updates.staged().is_some());
    assert!(pending::since(&r.main, Utc::now()).await.is_some());
    assert_eq!(r.a_start_installs().await.as_deref(), Some("0.2.0"));

    r.collector_answers(&wishes("stable"));
    r.report_at(0).await;
    assert_eq!(r.channel().await, ("stable".into(), by("collector")));
    assert!(r.updates.staged().is_none(), "forgotten in memory");
    assert!(pending::since(&r.main, Utc::now()).await.is_none());
    let refused = r.updates.install_by_operator("cli").await.unwrap_err();
    assert!(
        refused.line().contains("nothing is staged"),
        "{}",
        refused.line()
    );
    assert_eq!(r.a_start_installs().await, None, "forgotten on disk");
    assert_eq!(r.updates.check().await.unwrap(), "up to date (0.0.1)");
    assert_eq!(
        r.report_at(30).await.last_check.as_deref(),
        Some("up_to_date")
    );
}

/// The reports say who installs a release that is ready, which one waits and since when, and how
/// the last installation that ENDED came out — each from what the gateway keeps anyway, which a
/// report only reads; what cannot be believed or read is left out and the report still goes.
#[tokio::test(flavor = "multi_thread")]
async fn the_reports_say_who_installs_what_waits_and_how_the_last_install_ended() {
    let mut r = Rig::new(|_| {}).await;
    r.updates.check().await.unwrap();
    auto_install::set(&r.main, AutoInstall::OnRequest, "test")
        .await
        .unwrap();
    let kept = "2026-12-20T07:08:09.123456+00:00";
    let meta = |key: &'static str| prro::problems::store::meta_get(&r.main, key);
    assert!(meta(pending::SINCE_KEY).await.unwrap().is_some());
    prro::problems::store::meta_set(&r.main, pending::SINCE_KEY, kept)
        .await
        .unwrap();
    let said = r.updates.for_report(&r.main).await;
    assert_eq!(said.only_by_button, Some(true));
    assert_eq!(
        said.waiting,
        Some(c::UpdateWaiting {
            version: "0.2.0".into(),
            since: Some("2026-12-20T07:08:09Z".into()),
        })
    );
    assert_eq!(said.last_install, None);

    // A time that cannot be believed is no time — and stays as it is: the updater's own to mend.
    let ahead = (Utc::now() + Duration::days(2)).to_rfc3339();
    for stored in [ahead.as_str(), "yesterday"] {
        prro::problems::store::meta_set(&r.main, pending::SINCE_KEY, stored)
            .await
            .unwrap();
        let waiting = r.updates.for_report(&r.main).await.waiting.unwrap();
        assert_eq!((waiting.version.as_str(), waiting.since), ("0.2.0", None));
        assert_eq!(
            meta(pending::SINCE_KEY).await.unwrap().as_deref(),
            Some(stored),
            "a report changes nothing"
        );
    }

    let file = r.updates.layout().state_file();
    for (phase, outcome) in [
        (Phase::Quiescing, None),
        (Phase::Swapping, None),
        (Phase::AwaitingConfirmation, None),
        (Phase::RollingBack, None),
        (Phase::Confirmed, Some("confirmed")),
        (Phase::RolledBack, Some("rolled_back")),
        (Phase::NotInstalled, Some("not_installed")),
    ] {
        let state = UpdateState {
            schema_version: STATE_SCHEMA_VERSION,
            phase,
            from_version: "0.0.1".into(),
            to_version: "0.1.9".into(),
            urgency: "urgent".into(),
            package: None,
            package_sha256: None,
            issued_at: None,
            backup_main: None,
            backup_secure: None,
            db_path: "m.db".into(),
            secure_db_path: "s.db".into(),
            attempts: 1,
            db_restored: false,
            last_result: Some("words of a person's PC".into()),
            updated_at: String::new(),
            failed_package: None,
            rollback_retries: None,
        };
        state::store(&file, &state).unwrap();
        let ended = state::load(&file).unwrap().unwrap().updated_at;
        let ended = DateTime::parse_from_rfc3339(&ended)
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            r.updates.for_report(&r.main).await.last_install,
            outcome.map(|outcome| c::UpdateInstall {
                version: "0.1.9".into(),
                at: prro::telemetry::rfc3339(ended),
                outcome: outcome.into(),
            }),
            "{phase:?}"
        );
    }

    // The same words in the report that leaves; a state file nobody can read costs them alone.
    let said = r.report_at(0).await;
    assert_eq!(said.last_install.unwrap().outcome, "not_installed");
    assert_eq!(said.only_by_button, Some(true));
    std::fs::write(&file, b"{ half a fi").unwrap();
    let said = r.report_at(930).await;
    assert_eq!((said.enabled, said.last_install), (true, None));
    assert_eq!(said.waiting.unwrap().version, "0.2.0");
}

/// The switch holds over a restart, and until the address in the config file is another one: then
/// the file wins for good, and what the switched channel staged goes with the switch.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_keeps_the_switch_and_another_configured_address_drops_it() {
    let mut r = Rig::new(|_| {}).await;
    r.publish("pilot", "0.3.0").await;
    r.collector_answers(&wishes("pilot"));
    r.report_at(0).await;
    r.start_again();
    r.updates.take_up_channel(&r.main).await;
    assert_eq!(r.channel().await, ("pilot".into(), by("collector")));
    r.updates.check().await.unwrap();
    assert_eq!(r.a_start_installs().await.as_deref(), Some("0.3.0"));
    r.report_at(5).await;
    assert_eq!(
        r.switches().await.len(),
        1,
        "the wish is remembered as done"
    );

    let was = r.updates_cfg.manifest_url.clone();
    r.updates_cfg.manifest_url = Some(format!("{}/channels/demo/t/m.json", r.source.uri()));
    r.start_again();
    assert_eq!(r.channel().await, ("demo".into(), None));
    assert_eq!(r.a_start_installs().await, None, "staged from `pilot`");
    assert_eq!(
        r.switches().await.last().unwrap(),
        &(
            "config".to_string(),
            serde_json::json!({"from": "pilot", "to": "demo", "via": "config"})
        )
    );
    r.updates_cfg.manifest_url = was;
    r.start_again();
    assert_eq!(
        r.channel().await,
        ("demo".into(), None),
        "dropped, not set aside"
    );

    // An address that names no channel: nothing to switch, and that is said.
    r.updates_cfg.manifest_url = Some(format!("{}/rel/manifest.json", r.source.uri()));
    r.start_again();
    let refused = r.updates.set_channel("pilot", "cli").await.unwrap_err();
    assert_eq!(refused.code(), "NO_CHANNEL_IN_ADDRESS");
    r.collector_answers(PLAIN);
    let said = r.report_at(10).await;
    assert_eq!(said.channel, None);
    assert_eq!(said.channel_refused.unwrap().by, "cli");
}

/// `prro admin update channel <name>` and its place in `status`.
#[tokio::test(flavor = "multi_thread")]
async fn the_command_line_switches_the_channel_the_same_way() {
    let r = Rig::new(|_| {}).await;
    r.publish("pilot", "0.3.0").await;
    let status = r.command(r#"{"command":"status"}"#).await;
    assert_eq!(
        status.stdout.last().unwrap(),
        "channel=demo (the config file's)"
    );
    let done = r.command(r#"{"command":"channel","name":"pilot"}"#).await;
    assert_eq!(
        (done.exit_code, done.stdout[0].as_str()),
        (
            0,
            "UPDATE_CHANNEL OK pilot (was demo): it offers 0.3.0 (urgent)"
        )
    );
    assert_eq!(r.channel().await, ("pilot".into(), by("cli")));
    let again = r.command(r#"{"command":"channel","name":"pilot"}"#).await;
    assert_eq!(
        (again.exit_code, again.stdout[0].as_str()),
        (0, "UPDATE_CHANNEL OK already pilot: nothing changed")
    );
    let status = r.command(r#"{"command":"status"}"#).await;
    assert!(
        status
            .stdout
            .last()
            .unwrap()
            .starts_with("channel=pilot (set by cli at "),
        "{status:?}"
    );
    assert!(
        status
            .stdout
            .iter()
            .any(|l| l.starts_with("manifest_url=") && l.contains("/channels/pilot/")),
        "{status:?}"
    );
    for (name, code) in [("Pilot", 64), ("-x", 64), ("absent", 69)] {
        let body = format!(r#"{{"command":"channel","name":"{name}"}}"#);
        let refused = r.command(&body).await;
        assert_eq!(refused.exit_code, code, "{refused:?}");
        assert!(refused.stderr[0].contains("Nothing was changed"));
    }
    assert_eq!(r.channel().await, ("pilot".into(), by("cli")));
    assert_eq!(r.switches().await.len(), 1);
    assert_eq!(r.refusals().await.len(), 3);
    for body in [
        r#"{"command":"channel"}"#,
        r#"{"command":"channel","name":"pilot","force":true}"#,
        r#"{"command":"status","name":"pilot"}"#,
    ] {
        assert_eq!(UpdateRequest::from_body(body.as_bytes()), None, "{body}");
    }
}

/// The admin page's block «Канал оновлень»: what is in force, the switch — signed in, with the
/// form's token — and a refusal in words.
#[tokio::test(flavor = "multi_thread")]
async fn the_admin_page_shows_and_switches_the_channel() {
    const FORM: &str = "/shliuz/onovlennia/kanal";
    let r = Rig::new(|_| {}).await;
    r.publish("pilot", "0.3.0").await;
    let secure = prro::db::open_secure_pool(&r.cfg.database.secure_db_path)
        .await
        .unwrap();
    let router = admin_ui::router(
        AdminUiState::with_clock(
            r.main.clone(),
            secure,
            None,
            BOUND.parse().unwrap(),
            Arc::new(SystemClock),
            10,
        )
        .with_settings(AdminSettings {
            keys_dir: admin_ui::keys_dir_for(&r.cfg),
            config: r.cfg.clone(),
            loader: Arc::new(prro::runtime::key_loader::JksOperatorKeyLoader),
            provider: Arc::new(NoNetwork),
        })
        .with_updates(Some(r.updates.clone())),
    );
    let (cookie, csrf) = sign_in(&router).await;
    let seen = |body: &str| {
        visible_text(body)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let page = send(&router, get("/shliuz", Some(&cookie))).await;
    ok_page(&page);
    let text = seen(&page.body);
    assert!(
        text.contains("Канал оновлень Канал demo Вибрано у файлі налаштувань"),
        "{text}"
    );

    let to = |csrf: &str, name: &str| {
        let form = [("csrf", csrf), ("channel", name)];
        post(FORM, Some(&cookie), &form)
    };
    let out = send(&router, post(FORM, None, &[("channel", "pilot")])).await;
    assert_eq!(out.location(), Some("/login"));
    let forged = send(&router, to("forged", "pilot")).await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);
    assert_eq!(r.channel().await, ("demo".into(), None));

    let done = send(&router, to(&csrf, "pilot")).await;
    ok_page(&done);
    let text = seen(&done.body);
    assert!(
        text.contains("Збережено: канал pilot.") && text.contains("Канал pilot Вибрано на цій"),
        "{text}"
    );
    assert_eq!(r.channel().await, ("pilot".into(), by("admin_ui")));
    for (name, why) in [
        ("<b>", "назва каналу — від 1 до 32 символів"),
        ("absent", "на каналі немає перевіреного випуску"),
    ] {
        let refused = send(&router, to(&csrf, name)).await;
        ok_page(&refused);
        let text = seen(&refused.body);
        assert!(
            text.contains("Канал не змінено:") && text.contains(why),
            "{text}"
        );
    }
    assert_eq!(r.channel().await, ("pilot".into(), by("admin_ui")));

    // Chosen by another entrance: said in words too.
    r.publish("stable", "0.3.0").await;
    for (channel, via, words) in [
        ("demo", "cli", "командою prro admin"),
        ("stable", "collector", "розробник (збирач звітів)"),
    ] {
        r.updates.set_channel(channel, via).await.unwrap();
        let page = send(&router, get("/shliuz", Some(&cookie))).await;
        ok_page(&page);
        let text = seen(&page.body);
        assert!(
            text.contains(&format!("Канал {channel} Вибрано {words}")),
            "{text}"
        );
    }
}
