//! Admission by the collector, the gateway's side: an installation without an enrollment key
//! waits (its reports stay queued, it sends its card once per interval), is admitted (the
//! queue goes in order), or is refused (it stops and empties the queue).
//!
//! The collector is a local stub that answers the bodies both sides agree on
//! (`prro_telemetry_contract::golden` — the collector's own tests assert it produces them).
//! Invented numbers only.

use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::IntoResponse;
use chrono::{DateTime, Duration, TimeZone, Utc};
use prro::db::models::enums::FiscalMode;
use prro::db::repositories::fiscal_number_config as fn_repo;
use prro::telemetry::admission::{self, Standing};
use prro::telemetry::runner::Runner;
use prro::telemetry::send::Sent;
use prro::telemetry::{consent, queue, TelemetryHandle};
use prro_telemetry_contract as c;
use sqlx::SqlitePool;

const WAITING: (u16, &str) = (202, c::golden::WAITING);
const ADMITTED: (u16, &str) = (200, c::golden::ADMITTED);
const REFUSED: (u16, &str) = (403, c::golden::REFUSED);
const ORDINARY: (u16, &str) = (200, c::golden::ORDINARY);
const OLD: (u16, &str) = (200, c::golden::OLD_COLLECTOR);

fn at(secs: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 9, 0, 0, 0).unwrap() + Duration::seconds(secs)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Got {
    Pulse,
    /// The report's number.
    Queue(u64),
    /// Its body is in [`Stub::cards`].
    Card,
}

struct Answers {
    pulse: (u16, &'static str),
    card: (u16, &'static str),
    queue: (u16, &'static str),
    /// The first queue sends' answers, before `queue`.
    first: Vec<(u16, &'static str)>,
}

struct Stub {
    url: String,
    got: Arc<Mutex<Vec<Got>>>,
    /// Every card's JSON, exactly as sent.
    cards: Arc<Mutex<Vec<String>>>,
    answers: Arc<Mutex<Answers>>,
}

impl Stub {
    /// What came since the last call, the pulses left out.
    fn reports(&self) -> Vec<Got> {
        let mut got = std::mem::take(&mut *self.got.lock().unwrap());
        got.retain(|g| *g != Got::Pulse);
        got
    }
    fn set(&self, change: impl FnOnce(&mut Answers)) {
        change(&mut self.answers.lock().unwrap());
    }
}

fn seq_of(body: &[u8]) -> u64 {
    // A stored-gzip body carries its JSON as it is.
    let text = String::from_utf8_lossy(body);
    let from = text.find("\"seq\": ").expect("a report's seq") + 7;
    let digits: String = text[from..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().unwrap()
}

/// The JSON of a card send: one stored gzip block, and a card in it — nothing more.
fn card_json(body: &[u8]) -> String {
    let len = usize::from(u16::from_le_bytes([body[11], body[12]]));
    let text = String::from_utf8(body[15..15 + len].to_vec()).unwrap();
    serde_json::from_str::<c::AdmissionCard>(&text).expect("an admission card");
    text
}

async fn stub(
    pulse: (u16, &'static str),
    card: (u16, &'static str),
    queue: (u16, &'static str),
) -> Stub {
    let got = Arc::new(Mutex::new(Vec::new()));
    let answers = Arc::new(Mutex::new(Answers {
        pulse,
        card,
        queue,
        first: vec![],
    }));
    let cards = Arc::new(Mutex::new(Vec::new()));
    let (g, a, all_cards) = (got.clone(), answers.clone(), cards.clone());
    let app = axum::Router::new().fallback(
        move |uri: Uri, headers: HeaderMap, body: axum::body::Bytes| async move {
            let says = headers
                .get(c::ADMISSION_HEADER)
                .map(|v| v.to_str().unwrap().to_string());
            let mut a = a.lock().unwrap();
            let (what, (status, text)) = if uri.path() == c::PULSE_PATH {
                assert_eq!(says.as_deref(), Some("1"));
                (Got::Pulse, a.pulse)
            } else if says.as_deref() == Some("card") {
                all_cards.lock().unwrap().push(card_json(&body));
                (Got::Card, a.card)
            } else {
                let seq = seq_of(&body);
                match says.as_deref() {
                    Some("1") if a.first.is_empty() => (Got::Queue(seq), a.queue),
                    Some("1") => (Got::Queue(seq), a.first.remove(0)),
                    other => panic!("the admission header: {other:?}"),
                }
            };
            g.lock().unwrap().push(what);
            (StatusCode::from_u16(status).unwrap(), text).into_response()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Stub {
        url,
        got,
        cards,
        answers,
    }
}

struct Gw {
    dir: tempfile::TempDir,
    main: SqlitePool,
    handle: TelemetryHandle,
}

impl Gw {
    fn cfg_text(dir: &std::path::Path, url: &str, extra: &str) -> String {
        format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
             secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n\n\
             [telemetry]\nurl = \"{url}\"\n{extra}\n",
            dir.join("main.db").display(),
            dir.join("secure.db").display()
        )
    }

    async fn new(url: &str, extra: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let main = prro::db::open_pool(&dir.path().join("main.db"))
            .await
            .unwrap();
        let handle = Self::handle(dir.path(), url, extra);
        consent::set_level(&main, 1, true, &handle.queue_dir, "t")
            .await
            .unwrap();
        Self { dir, main, handle }
    }

    fn handle(dir: &std::path::Path, url: &str, extra: &str) -> TelemetryHandle {
        let cfg = prro::config::AppConfig::from_toml(&Self::cfg_text(dir, url, extra)).unwrap();
        TelemetryHandle::new(&cfg, Arc::new(tokio::sync::Notify::new()), at(0))
    }

    /// The gateway started (again) with these settings.
    fn runner(&self, url: &str, extra: &str) -> Runner {
        Runner::new(self.main.clone(), Self::handle(self.dir.path(), url, extra))
    }

    fn queued(&self) -> Vec<u64> {
        queue::list(&self.handle.queue_dir)
            .iter()
            .map(|q| q.seq)
            .collect()
    }

    async fn standing(&self) -> Standing {
        admission::standing(&self.main, None).await.unwrap()
    }

    /// As if the collector had answered so before.
    async fn stands(self, standing: Standing) -> Self {
        admission::keep(&self.main, standing, None).await.unwrap();
        self
    }
}

async fn tick(r: &mut Runner, secs: i64) -> prro::telemetry::runner::Did {
    r.tick_at(at(secs)).await.unwrap()
}

#[tokio::test]
async fn waiting_it_keeps_making_reports_and_sends_its_card_once_per_interval() {
    let s = stub(WAITING, WAITING, ORDINARY).await;
    let g = Gw::new(&s.url, "").await;
    let mut r = g.runner(&s.url, "");
    let did = tick(&mut r, 0).await;
    assert_eq!(did.pulse, Some(Sent::Admission(c::Admission::Waiting)));
    assert!(did.queued && did.delivered == 0 && !did.send_failed);
    assert_eq!(s.reports(), [Got::Card]);
    assert_eq!(g.standing().await, Standing::Waiting);

    // Not again inside the interval, a report made soon after a problem included.
    r.report_soon(at(60));
    assert!(tick(&mut r, 120).await.queued);
    tick(&mut r, 300).await;
    assert_eq!(s.reports(), []);
    // The usual cadence goes on: a card goes, all reports wait.
    assert!(tick(&mut r, 1020).await.queued);
    assert_eq!(s.reports(), [Got::Card]);
    assert!(tick(&mut r, 1920).await.queued);
    assert_eq!(s.reports(), [Got::Card]);
    assert_eq!(g.queued(), [1, 2, 3, 4], "nothing left the queue");
    // What left is on the page, exactly.
    assert_eq!(
        queue::last_sent(&g.handle.queue_dir).unwrap(),
        s.cards.lock().unwrap()[2].as_bytes()
    );

    // A restart does not forget it.
    let mut r = g.runner(&s.url, "");
    s.set(|a| a.pulse = (503, ""));
    tick(&mut r, 2000).await;
    assert_eq!(s.reports(), [Got::Card]);
}

/// The card this gateway sends is the golden one (which the collector's tests read), with this
/// gateway's id, version, build and platform.
#[tokio::test]
async fn the_card_is_the_golden_one_with_this_gateways_registers() {
    let s = stub(WAITING, WAITING, ORDINARY).await;
    let g = Gw::new(&s.url, "").await;
    for (fiscal_number, tax_number, org_name) in [
        ("4000000001", "12345678", Some(" ТОВ\n«Кава» ")),
        // Not a number, no name: neither leaves.
        ("4000000002", "—", None),
    ] {
        fn_repo::insert(
            &g.main,
            &fn_repo::NewFnConfig {
                fiscal_number: fiscal_number.into(),
                tax_number: tax_number.into(),
                vat_payer_inn: None,
                fiscal_mode: FiscalMode::Prod,
                org_name: org_name.map(Into::into),
                point_name: Some("Кіоск".into()),
                org_address: Some("вул. Тиха, 1".into()),
                tsp_enabled: false,
                offline_enabled: true,
                national_check_enabled: false,
                min_offline_codes: 0,
                max_offline_codes: 0,
            },
        )
        .await
        .unwrap();
    }
    tick(&mut g.runner(&s.url, ""), 0).await;

    let mut want: c::AdmissionCard = serde_json::from_str(c::golden::CARD).unwrap();
    want.install_id = prro::telemetry::install_identity(&g.main).await.unwrap().0;
    want.version = prro::problems::gateway_version();
    want.build = Some(prro::telemetry::BUILD.into());
    want.target = Some(prro::telemetry::TARGET.into());
    let sent = s.cards.lock().unwrap()[0].clone();
    assert_eq!(sent, serde_json::to_string(&want).unwrap());

    // The report carries the same values (one source).
    let item = &queue::list(&g.handle.queue_dir)[0];
    let report: c::Report = serde_json::from_slice(&std::fs::read(&item.path).unwrap()).unwrap();
    let of_report: Vec<c::AdmissionCardRegister> =
        report.registers.iter().map(Into::into).collect();
    assert_eq!(of_report, want.registers);
    assert_eq!(report.gateway.version, want.version);
    assert_eq!(report.gateway.build, want.build);
    assert_eq!(report.gateway.target, want.target);
}

#[tokio::test]
async fn waiting_the_queue_keeps_its_bound_and_drops_the_oldest() {
    let s = stub(WAITING, WAITING, ORDINARY).await;
    let extra = "queue_max_reports = 3";
    let g = Gw::new(&s.url, extra).await;
    let mut r = g.runner(&s.url, extra);
    for n in 0..5 {
        tick(&mut r, n * 900).await;
    }
    assert_eq!(g.queued(), [3, 4, 5]);
    assert_eq!(
        prro::problems::store::meta_get(&g.main, prro::telemetry::META_DROPPED)
            .await
            .unwrap()
            .as_deref(),
        Some("2")
    );
}

/// Admitted — by the list on seeing the card, or by a person, which the next pulse's ordinary
/// answer tells: the whole queue at once, oldest first.
#[tokio::test]
async fn admitted_it_sends_the_whole_queue_in_order() {
    let queue = [Got::Queue(1), Got::Queue(2), Got::Queue(3)];
    for (pulse, card, first) in [
        (WAITING, ADMITTED, vec![Got::Card]),
        (ORDINARY, WAITING, vec![]),
    ] {
        let s = stub(WAITING, WAITING, ORDINARY).await;
        let g = Gw::new(&s.url, "").await;
        let mut r = g.runner(&s.url, "");
        tick(&mut r, 0).await;
        tick(&mut r, 900).await;
        s.reports();
        s.set(|a| {
            a.pulse = pulse;
            a.card = card;
        });
        let did = tick(&mut r, 1800).await;
        assert_eq!(did.delivered, 3);
        assert_eq!(s.reports(), [first, queue.to_vec()].concat());
        assert!(g.queued().is_empty());
        assert_eq!(g.standing().await, Standing::Admitted);
        // From now on as any gateway.
        s.set(|a| a.pulse = ORDINARY);
        assert_eq!(tick(&mut r, 2700).await.delivered, 1);
        assert_eq!(s.reports(), [Got::Queue(4)]);
    }
}

/// The answer `admitted` was lost: nothing is lost with it, the next card send gets it again.
#[tokio::test]
async fn a_lost_admitted_answer_is_asked_for_again_and_no_report_is_lost() {
    let s = stub(WAITING, (503, ""), ORDINARY).await;
    let g = Gw::new(&s.url, "").await;
    let mut r = g.runner(&s.url, "");
    assert!(tick(&mut r, 0).await.send_failed);
    assert_eq!(g.queued(), [1]);
    s.set(|a| a.card = ADMITTED);
    tick(&mut r, 30).await;
    assert_eq!(s.reports(), [Got::Card], "the backoff holds");
    assert_eq!(tick(&mut r, 60).await.delivered, 1, "and then again");
    assert_eq!(s.reports(), [Got::Card, Got::Queue(1)]);
}

/// Without a key no report leaves before the collector's first answer, however often the
/// gateway starts; whether an answer is one is decided by its words, not by its status.
#[tokio::test]
async fn without_a_key_no_report_leaves_before_the_first_answer() {
    const NONE: (u16, &str) = (503, "");
    const NOT_OURS: (u16, &str) = (200, "<html>sign in to the network</html>");
    const ODD: (u16, &str) = (200, r#"{"admission":"on_holiday"}"#);
    for (pulse, card) in [
        (NONE, NONE),
        (NOT_OURS, NOT_OURS),
        (ODD, ODD),
        ((401, "unauthorized"), (401, "unauthorized")),
    ] {
        let s = stub(pulse, card, ORDINARY).await;
        let g = Gw::new(&s.url, "").await;
        assert_eq!(g.standing().await, Standing::Unanswered);
        let mut r = g.runner(&s.url, "");
        assert!(tick(&mut r, 0).await.send_failed);
        tick(&mut r, 900).await;
        for restart in [1000, 1100] {
            tick(&mut g.runner(&s.url, ""), restart).await;
        }
        assert_eq!(s.reports(), vec![Got::Card; 4], "{pulse:?}");
        assert_eq!(g.queued(), [1, 2, 3, 4], "{pulse:?}");
        assert_eq!(g.standing().await, Standing::Unanswered, "{pulse:?}");
    }

    // The first answer, to the pulse or to the card.
    let queued = Got::Queue(1);
    for (pulse, card, sent, standing) in [
        (ORDINARY, NONE, vec![queued.clone()], Standing::Admitted),
        (OLD, NONE, vec![queued.clone()], Standing::Admitted),
        (WAITING, NONE, vec![Got::Card], Standing::Waiting),
        (REFUSED, NONE, vec![], Standing::Refused),
        (
            NONE,
            ORDINARY,
            vec![Got::Card, queued.clone()],
            Standing::Admitted,
        ),
        (
            NONE,
            ADMITTED,
            vec![Got::Card, queued.clone()],
            Standing::Admitted,
        ),
        (NONE, WAITING, vec![Got::Card], Standing::Waiting),
        (NONE, REFUSED, vec![Got::Card], Standing::Refused),
    ] {
        let s = stub(pulse, card, ORDINARY).await;
        let g = Gw::new(&s.url, "").await;
        tick(&mut g.runner(&s.url, ""), 0).await;
        assert_eq!(s.reports(), sent, "{pulse:?} {card:?}");
        assert_eq!(g.standing().await, standing, "{pulse:?} {card:?}");
        if standing == Standing::Admitted {
            // Known from now on, over a restart and an outage too. For a report the status
            // decides, as ever.
            s.set(|a| {
                a.pulse = NONE;
                a.queue = NOT_OURS;
            });
            let did = tick(&mut g.runner(&s.url, ""), 900).await;
            assert_eq!(did.delivered, 1);
            assert_eq!(s.reports(), [Got::Queue(2)]);
        }
    }
}

/// With a key nothing waits for a first answer.
#[tokio::test]
async fn with_a_key_the_queue_goes_without_a_first_answer() {
    let s = stub((503, ""), WAITING, ORDINARY).await;
    let key = "enrollment_key = \"KEY-1\"";
    let g = Gw::new(&s.url, key).await;
    assert_eq!(tick(&mut g.runner(&s.url, key), 0).await.delivered, 1);
    assert_eq!(s.reports(), [Got::Queue(1)]);
    // A blank one is no key.
    let blank = "enrollment_key = \" \"";
    let g = Gw::new(&s.url, blank).await;
    s.set(|a| a.card = (503, ""));
    tick(&mut g.runner(&s.url, blank), 0).await;
    assert_eq!(s.reports(), [Got::Card]);
}

/// The pulse got no answer, so the first thing the collector says is said to a queued report.
#[tokio::test]
async fn an_answer_about_admission_to_a_queued_report_is_no_delivery() {
    let s = stub((503, ""), WAITING, ORDINARY).await;
    s.set(|a| a.first = vec![WAITING]);
    let g = Gw::new(&s.url, "").await.stands(Standing::Admitted).await;
    let mut r = g.runner(&s.url, "");
    let did = tick(&mut r, 0).await;
    assert_eq!((did.delivered, did.set_aside), (0, 0));
    assert_eq!(s.reports(), [Got::Queue(1)]);
    assert_eq!(g.queued(), [1]);
    assert_eq!(g.standing().await, Standing::Waiting);
    tick(&mut r, 300).await;
    assert_eq!(s.reports(), [], "it has shown our registers: no card yet");

    // On the list: admitted by it, and the same report goes again.
    let s = stub((503, ""), WAITING, ORDINARY).await;
    s.set(|a| a.first = vec![ADMITTED]);
    let g = Gw::new(&s.url, "").await.stands(Standing::Admitted).await;
    let mut r = g.runner(&s.url, "");
    assert_eq!(tick(&mut r, 0).await.delivered, 1);
    assert_eq!(s.reports(), [Got::Queue(1), Got::Queue(1)]);
    assert_eq!(g.standing().await, Standing::Admitted);

    // A collector that says `admitted` for ever, or a word of a newer one: not a delivery,
    // not a refusal of the report — it waits.
    for odd in [ADMITTED, (200, r#"{"admission":"on_holiday"}"#)] {
        let s = stub(OLD, WAITING, odd).await;
        let g = Gw::new(&s.url, "").await;
        let mut r = g.runner(&s.url, "");
        let did = tick(&mut r, 0).await;
        assert!(did.send_failed && did.delivered == 0);
        assert_eq!(g.queued(), [1]);
        assert!(s.reports().len() <= 2);
    }
}

#[tokio::test]
async fn refused_it_empties_the_queue_and_sends_nothing_until_another_key_is_configured() {
    let s = stub(WAITING, WAITING, ORDINARY).await;
    let old_key = "enrollment_key = \"KEY-OLD\"";
    let g = Gw::new(&s.url, old_key).await;
    let mut r = g.runner(&s.url, old_key);
    tick(&mut r, 0).await;
    tick(&mut r, 900).await;
    assert_eq!(g.queued().len(), 2);
    s.set(|a| {
        a.pulse = REFUSED;
        a.card = REFUSED;
    });
    let did = tick(&mut r, 1800).await;
    assert_eq!(did.pulse, Some(Sent::Admission(c::Admission::Refused)));
    assert!(!did.queued);
    assert!(g.queued().is_empty(), "purged");
    assert_eq!(g.standing().await, Standing::Refused);

    // Silence: no pulse, no report, not at a stop, not after a restart, not without the key.
    s.got.lock().unwrap().clear();
    r.report_soon(at(1900));
    for secs in [1900, 2700, 90_000] {
        assert_eq!(tick(&mut r, secs).await, Default::default());
    }
    assert_eq!(r.stopping_pulse(at(90_001)).await, None);
    for settings in [old_key, "", "enrollment_key = \" \""] {
        let mut r = g.runner(&s.url, settings);
        assert_eq!(tick(&mut r, 90_010).await, Default::default());
    }
    assert!(s.got.lock().unwrap().is_empty());
    assert!(g.queued().is_empty());

    // Another key: it tries again — and the refusal is forgotten for good.
    s.set(|a| a.pulse = ORDINARY);
    let mut r = g.runner(&s.url, "enrollment_key = \"KEY-NEW\"");
    assert_eq!(tick(&mut r, 90_020).await.delivered, 1);
    let mut r = g.runner(&s.url, "");
    assert_eq!(tick(&mut r, 90_030).await.delivered, 1);
}

/// Refused on a card send or on a queued report (the pulse got no answer).
#[tokio::test]
async fn a_refusal_is_taken_from_any_send() {
    for (card, queued) in [(REFUSED, ORDINARY), (WAITING, REFUSED)] {
        let s = stub((503, ""), card, queued).await;
        let before = if card == REFUSED {
            Standing::Waiting
        } else {
            Standing::Admitted
        };
        let g = Gw::new(&s.url, "").await.stands(before).await;
        let mut r = g.runner(&s.url, "");
        let did = tick(&mut r, 0).await;
        assert_eq!((did.delivered, did.set_aside), (0, 0));
        assert_eq!(s.reports().len(), 1);
        assert!(g.queued().is_empty());
        assert_eq!(g.standing().await, Standing::Refused);
    }
}

/// 401 and a 403 that is not about admission: as before — the report is refused, not us.
#[tokio::test]
async fn a_401_or_another_403_is_what_it_was() {
    for answer in [
        (401, "unauthorized"),
        (403, "forbidden"),
        (403, c::golden::WAITING),
    ] {
        let s = stub(answer, WAITING, answer).await;
        let g = Gw::new(&s.url, "").await.stands(Standing::Admitted).await;
        let mut r = g.runner(&s.url, "");
        let did = tick(&mut r, 0).await;
        assert_eq!(did.pulse, Some(Sent::Refused(answer.0)));
        tick(&mut r, 60).await;
        assert_eq!(tick(&mut r, 180).await.set_aside, 1);
        assert_eq!(g.standing().await, Standing::Admitted);
    }
}

/// A refused card says nothing about the report: it stays, and is not set aside.
#[tokio::test]
async fn a_card_the_collector_does_not_take_costs_no_report() {
    let s = stub(WAITING, (400, "too many registers"), ORDINARY).await;
    let g = Gw::new(&s.url, "").await;
    let mut r = g.runner(&s.url, "");
    // The pulse of 300 s is answered `waiting` and does not shorten the backoff.
    for (secs, tried) in [
        (0, true),
        (60, true),
        (180, true),
        (300, false),
        (420, true),
    ] {
        let did = tick(&mut r, secs).await;
        assert!(did.send_failed == tried && did.set_aside == 0, "{secs}");
    }
    assert_eq!(s.reports(), vec![Got::Card; 4]);
    assert_eq!(g.queued(), [1]);
}

#[tokio::test]
async fn an_old_collectors_answer_is_a_delivery_as_before() {
    let s = stub(OLD, WAITING, OLD).await;
    let g = Gw::new(&s.url, "").await;
    let mut r = g.runner(&s.url, "");
    let did = tick(&mut r, 0).await;
    assert_eq!(did.pulse, Some(Sent::Delivered(None)));
    assert_eq!(did.delivered, 1);
    assert_eq!(s.reports(), [Got::Queue(1)]);

    // An older collector is back while we wait, and knows us: its pulse answer says so. It
    // knows no cards, and its answer to one is no delivery and no admission.
    for pulse in [OLD, (503, "")] {
        let s = stub(pulse, OLD, OLD).await;
        let g = Gw::new(&s.url, "").await.stands(Standing::Waiting).await;
        let mut r = g.runner(&s.url, "");
        let did = tick(&mut r, 0).await;
        if pulse == OLD {
            assert_eq!((did.delivered, did.send_failed), (1, false));
            assert_eq!(s.reports(), [Got::Queue(1)]);
            assert_eq!(g.standing().await, Standing::Admitted);
        } else {
            assert_eq!((did.delivered, did.send_failed), (0, true));
            assert_eq!(s.reports(), [Got::Card]);
            assert_eq!(g.queued(), [1]);
            assert_eq!(g.standing().await, Standing::Waiting);
        }
    }
}

/// Admitted by the card and `waiting` to the queue in the same breath (a collector restored
/// from a backup, two of them behind one name): we wait again, and do not repeat every tick.
#[tokio::test]
async fn told_to_wait_right_after_being_admitted_it_waits_and_does_not_repeat() {
    let s = stub(WAITING, ADMITTED, WAITING).await;
    let g = Gw::new(&s.url, "").await;
    let mut r = g.runner(&s.url, "");
    assert_eq!(tick(&mut r, 0).await.delivered, 0);
    assert_eq!(s.reports(), [Got::Card, Got::Queue(1)]);
    assert_eq!(g.standing().await, Standing::Waiting);
    for secs in [5, 10, 300] {
        tick(&mut r, secs).await;
    }
    assert_eq!(s.reports(), []);
    assert_eq!(g.queued(), [1]);
}

const SILENT: (u16, &str) = (503, "");
/// The collector's wish for a report every 30 s: in an ordinary answer, and beside one about
/// admission (no collector of ours puts it there).
const FASTER: (u16, &str) = (200, r#"{"report_faster":{"every_s":30,"for_s":86400}}"#);
const WAITING_FASTER: (u16, &str) = (
    202,
    r#"{"admission":"waiting","report_faster":{"every_s":30,"for_s":86400}}"#,
);
const ADMITTED_FASTER: (u16, &str) = (
    200,
    r#"{"admission":"admitted","report_faster":{"every_s":30,"for_s":86400}}"#,
);

/// The loop looks every 5 s, from `from` up to but not at `to`.
async fn look(r: &mut Runner, from: i64, to: i64) {
    for secs in (from..to).step_by(5) {
        tick(r, secs).await;
    }
}

/// The collector's faster pace is no road around the waiting: waiting, or not answered yet, the
/// gateway makes its reports at its own interval and sends none, whatever stands beside the
/// answer; and an answer to a card brings no pace even when it admits.
#[tokio::test]
async fn no_faster_pace_is_taken_with_an_answer_about_admission_or_to_a_card() {
    for (pulse, card, cards) in [
        (WAITING_FASTER, WAITING_FASTER, 2),
        (SILENT, WAITING_FASTER, 2),
        // Not answered: the card goes at the backoff, 0, 60, 180, 420 and 900 s.
        (SILENT, SILENT, 5),
    ] {
        let s = stub(pulse, card, ORDINARY).await;
        let g = Gw::new(&s.url, "").await;
        look(&mut g.runner(&s.url, ""), 0, 905).await;
        assert_eq!(s.reports(), vec![Got::Card; cards], "{pulse:?} {card:?}");
        assert_eq!(g.queued(), [1, 2], "{pulse:?} {card:?}: one per 900 s");
    }
    for card in [ADMITTED_FASTER, FASTER] {
        let s = stub(SILENT, card, SILENT).await;
        let g = Gw::new(&s.url, "").await;
        let mut r = g.runner(&s.url, "");
        look(&mut r, 0, 900).await;
        assert_eq!(s.reports()[..2], [Got::Card, Got::Queue(1)]);
        assert_eq!(g.standing().await, Standing::Admitted);
        assert_eq!(g.queued(), [1], "{card:?}: no second report before 900 s");
        // The twin: the same wish in the answer to a report is taken up.
        s.set(|a| a.queue = FASTER);
        look(&mut r, 900, 1000).await;
        assert!(s.reports().contains(&Got::Queue(4)), "{card:?}");
    }
}

/// Told to wait — by the answer to a report or to a pulse — while the faster pace lasts: the pace
/// is over, and the card goes once per the gateway's own interval, not every 30 s.
#[tokio::test]
async fn told_to_wait_the_faster_pace_is_over() {
    let s = stub(FASTER, WAITING, FASTER).await;
    let g = Gw::new(&s.url, "").await;
    let mut r = g.runner(&s.url, "");
    look(&mut r, 0, 90).await;
    assert_eq!(s.reports(), [1, 2, 3].map(Got::Queue), "the pace holds");
    s.set(|a| {
        a.pulse = SILENT;
        a.queue = WAITING;
    });
    look(&mut r, 90, 990).await;
    assert_eq!(s.reports(), [Got::Queue(4)], "it was told, and is quiet");
    assert_eq!(g.queued(), [4]);
    tick(&mut r, 990).await;
    assert_eq!(s.reports(), [Got::Card]);
    assert_eq!(g.queued(), [4, 5]);

    let s = stub(FASTER, WAITING, FASTER).await;
    let g = Gw::new(&s.url, "").await;
    let mut r = g.runner(&s.url, "");
    look(&mut r, 0, 300).await;
    assert_eq!(s.reports().len(), 10);
    s.set(|a| a.pulse = WAITING);
    look(&mut r, 300, 1170).await;
    assert_eq!(s.reports(), [Got::Card], "told by the pulse at 300 s");
    assert_eq!(g.queued(), [0u64; 0], "the last report was made at 270 s");
    look(&mut r, 1170, 1205).await;
    assert_eq!(s.reports(), [Got::Card]);
    assert_eq!(g.queued(), [11]);
}

#[tokio::test]
async fn the_command_says_that_it_waits_or_is_refused_with_the_install_id() {
    let g = Gw::new("http://127.0.0.1:9", "").await;
    let config = g.dir.path().join("prro.toml");
    let write = |extra: &str| {
        std::fs::write(
            &config,
            Gw::cfg_text(g.dir.path(), "http://127.0.0.1:9", extra),
        )
        .unwrap()
    };
    write("");
    let (id, _) = prro::telemetry::install_identity(&g.main).await.unwrap();
    let out = consent::run_cli(&config, None).await.unwrap();
    assert!(!out.contains("Стан:"), "{out}");

    admission::keep(&g.main, Standing::Waiting, None)
        .await
        .unwrap();
    let out = consent::run_cli(&config, None).await.unwrap();
    assert!(
        out.contains("Стан: Очікує підтвердження службою підтримки"),
        "{out}"
    );
    assert!(out.contains(&id), "{out}");

    admission::keep(&g.main, Standing::Refused, None)
        .await
        .unwrap();
    let out = consent::run_cli(&config, None).await.unwrap();
    assert!(
        out.contains("Стан: Служба підтримки відмовила цьому встановленню"),
        "{out}"
    );
    // Another key is configured: no longer said.
    write("enrollment_key = \"KEY-NEW\"");
    let out = consent::run_cli(&config, None).await.unwrap();
    assert!(!out.contains("Стан:") && !out.contains("KEY-NEW"), "{out}");
    // Sending is off: nothing to wait for.
    write("");
    let out = consent::run_cli(&config, Some(0)).await.unwrap();
    assert!(!out.contains("Стан:"), "{out}");
}
