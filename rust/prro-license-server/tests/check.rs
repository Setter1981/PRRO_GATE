//! The rules L1-L8 of the licence check, through the router.

mod common;

use axum::http::StatusCode;
use chrono::Duration;
use common::*;
use prro_license_contract::*;
use prro_license_server::actions::{change_term, trial_again, Basis, Change};
use prro_license_server::limits::{
    CHECKS_PER_INSTALL_PER_HOUR, NEW_REGISTERS_PER_ADDRESS_PER_DAY, REQUESTS_PER_ADDRESS_PER_HOUR,
};
use serde_json::json;

async fn extend(h: &H, months: u32) {
    change_term(&h.st, "test", REG, Change::Months(months), Basis::Paid, "")
        .await
        .unwrap();
}

async fn until(h: &H, day: &str) {
    let change = Change::Until(day.parse().unwrap());
    change_term(&h.st, "test", REG, change, Basis::Manual, "")
        .await
        .unwrap();
}

// ---------------------------------------------------------------- L1

#[tokio::test]
async fn l1_a_new_production_register_gets_one_trial_of_14_days() {
    let h = harness().await;
    let a = h.ask(reg(REG)).await;
    assert_eq!(a.state, RegisterState::Trial);
    let l = h.licence(&a);
    assert_eq!(l.kind, LicenceKind::Trial);
    assert_eq!(l.valid_from, t(START) - Duration::hours(24));
    assert_eq!(l.valid_to, t(START) + Duration::days(14));
    assert_eq!(a.trial_until, Some(l.valid_to));
    assert_eq!((l.tax_number.as_str(), l.dealer.as_str()), (TAX, ""));
    assert_eq!(a.paid_until, None);
    // The same licence to its last moment, then nothing, for good.
    h.clock.set(l.valid_to);
    let again = h.ask(reg(REG)).await;
    assert_eq!(
        (again.state, &again.licence),
        (RegisterState::Trial, &a.licence)
    );
    for later in [Duration::seconds(1), Duration::days(1), Duration::days(200)] {
        h.clock.set(l.valid_to + later);
        let a = h.ask(reg(REG)).await;
        assert_eq!((a.state, a.licence), (RegisterState::None, None), "{later}");
    }
    assert_eq!(h.count("SELECT COUNT(*) FROM trials").await, 1);
    assert_eq!(h.count("SELECT COUNT(*) FROM licences").await, 1);
}

#[tokio::test]
async fn l1_a_trial_a_person_gives_again_begins_with_the_next_check() {
    let h = harness().await;
    h.ask(reg(REG)).await;
    assert!(
        trial_again(&h.st, "test", REG, "").await.is_err(),
        "it runs"
    );
    h.clock.advance(Duration::days(15));
    trial_again(&h.st, "test", REG, "").await.unwrap();
    assert!(
        trial_again(&h.st, "test", REG, "").await.is_err(),
        "given already"
    );
    h.clock.advance(Duration::days(3));
    let l = h.licence(&h.ask(reg(REG)).await);
    assert_eq!((l.kind, l.issued_at), (LicenceKind::Trial, h.now()));
    assert_eq!(l.valid_to, h.now() + Duration::days(14));
    h.clock.advance(Duration::days(15));
    assert_eq!(h.ask(reg(REG)).await.state, RegisterState::None);
}

#[tokio::test]
async fn l1_a_test_register_is_only_seen() {
    let h = harness().await;
    let mut test = reg(REG);
    test.production = false;
    let a = h.ask(test.clone()).await;
    assert_eq!((a.state, &a.licence), (RegisterState::NotNeeded, &None));
    assert_eq!(a.trial_until, None);
    assert_eq!(
        h.count("SELECT COUNT(*) FROM registers WHERE production = 0 AND tax_number IS NULL")
            .await,
        1
    );
    for table in ["clients", "trials", "terms", "licences"] {
        let n = h.count(&format!("SELECT COUNT(*) FROM {table}")).await;
        assert_eq!(n, 0, "{table}");
    }
    // Said to be a production one later: a new production register.
    assert_eq!(h.ask(reg(REG)).await.state, RegisterState::Trial);
    // And it does not become a test one again because somebody says so.
    assert_eq!(h.ask(test).await.state, RegisterState::NotNeeded);
    assert_eq!(h.ask(reg(REG)).await.state, RegisterState::Trial);
}

// ---------------------------------------------------------------- L2, L4

#[tokio::test]
async fn l2_a_long_term_is_licensed_40_days_at_a_time() {
    let h = harness().await;
    h.ask(reg(REG)).await;
    extend(&h, 12).await;
    let a = h.ask(reg(REG)).await;
    assert_eq!(a.state, RegisterState::Licensed);
    assert_eq!(a.paid_until.unwrap().to_string(), "2028-03-10");
    let first = h.licence(&a);
    assert_eq!(first.kind, LicenceKind::Paid);
    assert_eq!(first.valid_to, t(START) + Duration::days(40));
    // More than 20 days left: the same text again.
    h.clock
        .set(t(START) + Duration::days(20) - Duration::seconds(1));
    assert_eq!(h.ask(reg(REG)).await.licence, a.licence);
    // 20 days left: the next one.
    h.clock.set(t(START) + Duration::days(20));
    let next = h.licence(&h.ask(reg(REG)).await);
    assert_eq!(next.serial, first.serial + 1);
    assert_eq!(next.issued_at, h.now());
    assert_eq!(next.valid_to, h.now() + Duration::days(40));
}

#[tokio::test]
async fn l2_l4_a_licence_reaches_three_days_past_the_term_and_then_there_is_none() {
    let h = harness().await;
    h.ask(reg(REG)).await;
    extend(&h, 1).await;
    let a = h.ask(reg(REG)).await;
    let l = h.licence(&a);
    // Paid until 2027-04-10; the end of 2027-04-13 in Kyiv.
    assert_eq!(a.paid_until.unwrap().to_string(), "2027-04-10");
    assert_eq!(l.valid_to, t("2027-04-13T21:00:00Z"));
    // It reaches the term's end: no other is issued, however little is left.
    h.clock.set(l.valid_to);
    let last = h.ask(reg(REG)).await;
    assert_eq!(
        (last.state, &last.licence),
        (RegisterState::Licensed, &a.licence)
    );
    h.clock.advance(Duration::seconds(1));
    let over = h.ask(reg(REG)).await;
    assert_eq!((over.state, over.licence), (RegisterState::None, None));
    assert_eq!(over.paid_until, a.paid_until, "the client sees since when");
}

#[tokio::test]
async fn l2_a_term_cut_short_ends_by_itself() {
    let h = harness().await;
    h.ask(reg(REG)).await;
    extend(&h, 12).await;
    let a = h.ask(reg(REG)).await;
    // Cut to the 1st of April (the trial is over by then): nothing is revoked, and nothing new is
    // issued although under 20 days are left of the old one.
    until(&h, "2027-04-01").await;
    h.clock.set(t("2027-04-04T21:00:00Z"));
    assert_eq!(h.ask(reg(REG)).await.licence, a.licence);
    // Past the cut term nothing is answered; the old one is over 40 days after it was issued.
    h.clock.advance(Duration::seconds(1));
    let over = h.ask(reg(REG)).await;
    assert_eq!((over.state, over.licence), (RegisterState::None, None));
    assert_eq!(h.count("SELECT COUNT(*) FROM licences").await, 2);
}

#[tokio::test]
async fn l2_a_licence_never_outlives_the_delegation() {
    let h = harness_without_delegation("").await;
    h.delegate(30).await;
    h.ask(reg(REG)).await;
    extend(&h, 12).await;
    let end = t(START) + Duration::days(30);
    let a = h.ask(reg(REG)).await;
    assert_eq!(h.licence(&a).valid_to, end);
    // Under 20 days are left, and a new one could last no longer: the same one, not one a check.
    h.clock.advance(Duration::days(15));
    assert_eq!(h.ask(reg(REG)).await.licence, a.licence);
    assert_eq!(h.ask(reg(REG)).await.licence, a.licence);
    // A new delegation: the next licence under it.
    h.delegate(365).await;
    let next = h.licence(&h.ask(reg(REG)).await);
    assert_eq!(next.valid_to, h.now() + Duration::days(40));
}

/// A PC clock a day behind does not find a fresh licence "not yet in force"; its moment of issue
/// is the true one.
#[tokio::test]
async fn a_fresh_licence_is_in_force_for_a_clock_a_day_slow() {
    let h = harness().await;
    for kind in [LicenceKind::Trial, LicenceKind::Paid] {
        if kind == LicenceKind::Paid {
            h.clock.advance(Duration::days(3));
            extend(&h, 12).await;
        }
        let a = h.check(&[reg(REG)]).await;
        let l = h.licence(&a.registers[0]);
        assert_eq!((l.kind, l.issued_at), (kind, a.server_time));
        let slow = |hours| in_force(&l, a.server_time - Duration::hours(hours));
        assert_eq!((slow(23), slow(25)), (true, false), "{kind:?}");
    }
}

/// Checks that come at once, half of them to another process over the same database: each register
/// gets a licence of its own serial and nobody is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn checks_at_once_get_serials_of_their_own() {
    let h = harness().await;
    let other =
        prro_license_server::state::open(h.st.cfg.clone(), h.clock.clone(), h.st.roots.clone())
            .await
            .unwrap();
    let mut asking = tokio::task::JoinSet::new();
    for n in 0..16 {
        let st = if n % 2 == 0 { &h.st } else { &other }.clone();
        let request = h.request(&[reg(&format!("43{n:08}"))]);
        asking.spawn(async move { prro_license_server::check::check(&st, &request, None).await });
    }
    let mut serials = Vec::new();
    while let Some(answered) = asking.join_next().await {
        let a = answered.unwrap();
        assert!(a.is_ok(), "assertion failed: refused: {:?}", a.err());
        serials.push(h.licence(&a.unwrap().registers[0]).serial);
    }
    serials.sort_unstable();
    assert_eq!(serials, (1..=16).collect::<Vec<u64>>());
}

#[tokio::test]
async fn a_benefit_is_named_in_the_licence() {
    let h = harness().await;
    h.ask(reg(REG)).await;
    change_term(&h.st, "test", REG, Change::Months(2), Basis::Benefit, "")
        .await
        .unwrap();
    assert_eq!(h.licence(&h.ask(reg(REG)).await).kind, LicenceKind::Benefit);
}

// ---------------------------------------------------------------- L5

#[tokio::test]
async fn l5_nothing_is_issued_without_a_delegation_in_force() {
    let h = harness_without_delegation("").await;
    let a = h.ask(reg(REG)).await;
    assert_eq!((a.state, a.licence), (RegisterState::None, None));
    assert!(a.notice.unwrap().contains("не видає"));
    assert_eq!(h.count("SELECT COUNT(*) FROM trials").await, 0);
    // The trial was not spent: it begins, whole, with the first licence.
    h.clock.advance(Duration::days(5));
    h.delegate(10).await;
    let l = h.licence(&h.ask(reg(REG)).await);
    assert_eq!((l.kind, l.issued_at), (LicenceKind::Trial, h.now()));
    assert_eq!(l.valid_to, h.now() + Duration::days(10), "the delegation's");
    // Paid, and the delegation is over: the state says paid, and there is no licence.
    extend(&h, 12).await;
    h.clock.advance(Duration::days(10) + Duration::seconds(1));
    let a = h.ask(reg(REG)).await;
    assert_eq!((a.state, a.licence), (RegisterState::Licensed, None));
    assert!(a.notice.is_some());
    h.delegate(365).await;
    assert_eq!(h.licence(&h.ask(reg(REG)).await).kind, LicenceKind::Paid);
}

/// A delegation that is not in force yet, and one of a root this program does not know any more.
#[tokio::test]
async fn l5_only_a_believed_delegation_in_its_term_counts() {
    let h = harness_without_delegation("").await;
    h.clock.advance(Duration::days(3));
    h.delegate(100).await;
    h.clock.advance(Duration::days(-3));
    assert_eq!(h.ask(reg(REG)).await.licence, None, "it begins in 3 days");
    h.clock.advance(Duration::days(3));
    h.licence(&h.ask(reg(REG)).await);
    let other_roots = prro_license_server::state::open(h.st.cfg.clone(), h.clock.clone(), vec![])
        .await
        .unwrap();
    let request = h.request(&[reg(REG2)]);
    let a = prro_license_server::check::check(&other_roots, &request, None)
        .await
        .unwrap();
    assert_eq!(a.registers[0].licence, None);
}

// ---------------------------------------------------------------- L6

fn names(dealer: &str) -> CheckRegister {
    CheckRegister {
        dealer_named: Some(dealer.into()),
        ..reg(REG)
    }
}

fn said(a: &RegisterAnswer) -> (String, AttachmentState) {
    let d = a.dealer.clone().expect("a dealer");
    (d.edrpou, d.state)
}

#[tokio::test]
async fn l6_a_named_dealer_waits_for_a_person() {
    use prro_license_server::actions::{add_dealer, answer_dealer};
    let (a, b) = ("20000001", "20000002");
    let h = harness().await;
    assert_eq!(h.ask(reg(REG)).await.dealer, None);
    let waits = h.ask(names(a)).await;
    assert_eq!(said(&waits), (a.into(), AttachmentState::Requested));
    assert_eq!(h.licence(&waits).dealer, "", "only a confirmed one");
    // Nothing said changes nothing.
    assert_eq!(
        said(&h.ask(reg(REG)).await),
        (a.into(), AttachmentState::Requested)
    );
    assert!(
        answer_dealer(&h.st, "test", REG, a, true).await.is_err(),
        "no such dealer yet"
    );
    add_dealer(&h.st, "test", a, "Дилер А").await.unwrap();
    add_dealer(&h.st, "test", b, "Дилер Б").await.unwrap();
    assert!(
        answer_dealer(&h.st, "test", REG, b, true).await.is_err(),
        "not the one that is asked"
    );
    answer_dealer(&h.st, "test", REG, a, true).await.unwrap();
    let now_his = h.ask(names(a)).await;
    assert_eq!(said(&now_his), (a.into(), AttachmentState::Confirmed));
    assert_eq!(h.licence(&now_his).dealer, a, "a licence that says so");

    // Another one over the confirmed: nothing changes until it is approved.
    let change = h.ask(names(b)).await;
    assert_eq!(said(&change), (b.into(), AttachmentState::ChangeRequested));
    assert_eq!(h.licence(&change).dealer, a);
    answer_dealer(&h.st, "test", REG, b, false).await.unwrap();
    // The gateway goes on naming it: refused, and not asked again.
    let refused = h.ask(names(b)).await;
    assert_eq!(said(&refused), (b.into(), AttachmentState::Refused));
    assert_eq!(h.licence(&refused).dealer, a);
    // The client names his own dealer again: nothing waits.
    assert_eq!(
        said(&h.ask(names(a)).await),
        (a.into(), AttachmentState::Confirmed)
    );
    h.ask(names(b)).await;
    answer_dealer(&h.st, "test", REG, b, true).await.unwrap();
    let moved = h.ask(names(b)).await;
    assert_eq!(said(&moved), (b.into(), AttachmentState::Confirmed));
    assert_eq!(h.licence(&moved).dealer, b);
}

#[tokio::test]
async fn a_mistyped_dealer_costs_nobody_the_licence() {
    let h = harness().await;
    let a = h.ask(names("2000-01")).await;
    h.licence(&a);
    assert_eq!(a.dealer, None);
    assert!(a.notice.unwrap().contains("ЄДРПОУ"));
}

// ---------------------------------------------------------------- L7

#[tokio::test]
async fn l7_an_installation_and_an_address_have_an_allowance_per_hour() {
    let h = harness().await;
    let body = serde_json::to_string(&h.request(&[reg(REG)])).unwrap();
    for _ in 0..CHECKS_PER_INSTALL_PER_HOUR {
        assert_eq!(h.post_check(body.clone()).await.status, StatusCode::OK);
    }
    let r = h.post_check(body.clone()).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    let e: ErrorAnswer = serde_json::from_str(&r.body).unwrap();
    assert_eq!(e.reason_code, reason::TOO_MANY_REQUESTS);
    h.ask(reg(REG)).await; // another installation at the same address
    let spent = CHECKS_PER_INSTALL_PER_HOUR + 2;
    for _ in spent..REQUESTS_PER_ADDRESS_PER_HOUR {
        assert_eq!(h.post_check("x").await.status, StatusCode::BAD_REQUEST);
    }
    assert_eq!(
        h.post_check("x").await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    *h.ip.lock().unwrap() = [192, 0, 2, 2];
    h.ask(reg(REG)).await;
    *h.ip.lock().unwrap() = [192, 0, 2, 1];
    h.clock.advance(Duration::hours(1));
    assert_eq!(h.post_check(body).await.status, StatusCode::OK);
}

/// `n` registers nobody has asked about.
fn many(from: u32, n: u32) -> Vec<CheckRegister> {
    (from..from + n)
        .map(|i| reg(&format!("41{i:08}")))
        .collect()
}

/// Whoever tries numbers one after another: once his allowance is spent, a client's register, a
/// test one and one nobody knows are answered word for word the same, and nothing is written.
#[tokio::test]
async fn without_the_allowance_a_known_register_is_answered_as_an_unknown_one() {
    use prro_license_server::export::everything;
    let h = harness().await;
    let mut test = reg(REG2);
    test.production = false;
    h.check_of("gw", &[names("20000001"), test]).await;
    extend(&h, 12).await;
    *h.ip.lock().unwrap() = [192, 0, 2, 66];
    h.check_of("stranger", &many(0, 50)).await;
    h.check_of("stranger", &many(50, 50)).await;

    let all = || async {
        let mut v = everything(&h.st, "test").await.unwrap();
        let tables = v.as_object_mut().unwrap();
        tables.remove("audit");
        v
    };
    let before = all().await;
    let asked = |f: &str, tax: &str| CheckRegister {
        tax_number: tax.into(),
        dealer_named: Some("20000002".into()),
        ..reg(f)
    };
    let unknown = "4999999999";
    for tax in [TAX, "99999999"] {
        let of = [asked(REG, tax), asked(REG2, tax), asked(unknown, tax)];
        let a = h.check_of("stranger", &of).await;
        let answers: Vec<_> = a
            .registers
            .iter()
            .map(|r| {
                let mut v = serde_json::to_value(r).unwrap();
                v.as_object_mut().unwrap().remove("fiscal_number").unwrap();
                v
            })
            .collect();
        assert_eq!(answers[0], answers[2], "a client's");
        assert_eq!(answers[1], answers[2], "a test one");
        assert_eq!(a.registers[2].state, RegisterState::None);
        assert!(a.registers[2].notice.as_ref().unwrap().contains("завтра"));
    }
    assert_eq!(all().await, before, "nothing is written");
    // The register's own installation is not charged, from this address too.
    let own = h.check_of("gw", &[reg(REG)]).await;
    assert_eq!(h.licence(&own.registers[0]).kind, LicenceKind::Paid);
}

/// A reinstalled gateway has a new id: it is charged once, and is the register's own after that.
#[tokio::test]
async fn a_reinstalled_gateway_is_charged_once() {
    let h = harness().await;
    h.check_of("old", &[reg(REG)]).await;
    // All but one.
    h.check_of("other", &many(0, 49)).await;
    h.check_of("other", &many(49, 49)).await;
    for _ in 0..3 {
        let a = h.check_of("new", &[reg(REG)]).await;
        h.licence(&a.registers[0]);
    }
    let a = h.check_of("old", &[reg(REG)]).await;
    assert_eq!(a.registers[0].licence, None, "the allowance was spent");
}

#[tokio::test]
async fn l7_an_address_begins_so_many_new_registers_a_day() {
    let h = harness().await;
    h.check_of("gw", &[reg(REG)]).await;
    h.check_of("gw", &many(0, 64)).await;
    let left = NEW_REGISTERS_PER_ADDRESS_PER_DAY - 65;
    let mut asked = many(64, 63);
    asked.push(reg(REG));
    let a = h.check_of("gw", &asked).await;
    let trials = a
        .registers
        .iter()
        .filter(|r| r.state == RegisterState::Trial)
        .count() as u32;
    assert_eq!(trials, left + 1, "the allowance, and the one known before");
    let over = &a.registers[left as usize];
    assert_eq!((over.state, &over.licence), (RegisterState::None, &None));
    assert!(over.notice.as_ref().unwrap().contains("завтра"));
    assert_eq!(
        h.count("SELECT COUNT(*) FROM registers").await,
        i64::from(NEW_REGISTERS_PER_ADDRESS_PER_DAY),
        "no row, so its trial is not spent"
    );
    *h.ip.lock().unwrap() = [192, 0, 2, 2];
    let elsewhere = h.ask(reg(&over.fiscal_number)).await;
    assert_eq!(elsewhere.state, RegisterState::Trial);
}

/// The sender's address is used for the limits and written nowhere.
#[tokio::test]
async fn l7_the_address_is_not_stored() {
    let h = harness().await;
    *h.ip.lock().unwrap() = [203, 0, 113, 77];
    h.ask(reg(REG)).await;
    let all = prro_license_server::export::everything(&h.st, "test")
        .await
        .unwrap()
        .to_string();
    assert!(all.contains(REG) && !all.contains("203.0.113.77"), "{all}");
}

// ---------------------------------------------------------------- L8, the request

#[tokio::test]
async fn l8_the_answer_carries_the_servers_time_in_utc() {
    let h = harness().await;
    let r = h
        .post_check(serde_json::to_string(&h.request(&[reg(REG)])).unwrap())
        .await;
    let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(v["server_time"], START);
    let text = v["registers"][0]["licence"]["licence"].as_str().unwrap();
    let licence: serde_json::Value = serde_json::from_str(text).unwrap();
    for field in ["valid_from", "valid_to", "issued_at"] {
        assert!(licence[field].as_str().unwrap().ends_with('Z'), "{field}");
    }
}

#[tokio::test]
async fn a_request_that_is_not_the_contracts_is_refused_and_records_nothing() {
    let h = harness().await;
    let good = serde_json::to_value(h.request(&[reg(REG)])).unwrap();
    let change = |f: &dyn Fn(&mut serde_json::Value)| {
        let mut v = good.clone();
        f(&mut v);
        v.to_string()
    };
    let register = |n: usize| {
        let mut r = good["registers"][0].clone();
        r["fiscal_number"] = json!(format!("42{n:08}"));
        r
    };
    for (what, body, code) in [
        ("not JSON", "{".to_string(), reason::BAD_REQUEST),
        ("no schema", "{}".to_string(), reason::BAD_SCHEMA),
        (
            "another schema",
            change(&|v| v["schema"] = json!(2)),
            reason::BAD_SCHEMA,
        ),
        (
            "an unknown field",
            change(&|v| v["colour"] = json!("green")),
            reason::BAD_REQUEST,
        ),
        (
            "a bad install id",
            change(&|v| v["install_id"] = json!("../x")),
            reason::BAD_REQUEST,
        ),
        (
            "no registers",
            change(&|v| v["registers"] = json!([])),
            reason::BAD_REQUEST,
        ),
        (
            "65 registers",
            change(&|v| v["registers"] = (0..65).map(register).collect()),
            reason::BAD_REQUEST,
        ),
        (
            "nine digits",
            change(&|v| v["registers"][0]["fiscal_number"] = json!("400000001")),
            reason::BAD_REQUEST,
        ),
        (
            "one register twice",
            change(&|v| v["registers"] = json!([register(1), register(1)])),
            reason::BAD_REQUEST,
        ),
        (
            "no tax number",
            change(&|v| v["registers"][0]["tax_number"] = json!("")),
            reason::BAD_REQUEST,
        ),
    ] {
        let r = h.post_check(body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{what}");
        let e: ErrorAnswer = serde_json::from_str(&r.body).unwrap();
        assert_eq!(e.reason_code, code, "{what}: {}", e.reason_text);
    }
    let r = h.post_check(" ".repeat(MAX_BODY_BYTES + 1)).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    let e: ErrorAnswer = serde_json::from_str(&r.body).unwrap();
    assert_eq!(e.reason_code, reason::TOO_LARGE);
    assert_eq!(h.count("SELECT COUNT(*) FROM registers").await, 0);
    h.check(
        &(0..64)
            .map(|n| reg(&format!("42{n:08}")))
            .collect::<Vec<_>>(),
    )
    .await;
}

// ---------------------------------------------------------------- whose register it is

fn of_another(fiscal_number: &str) -> CheckRegister {
    CheckRegister {
        tax_number: "99999999".into(),
        ..reg(fiscal_number)
    }
}

/// Whose a register is is said by its first check as a production one. A later check that names
/// another number changes nothing of it, in a trial and in a term, and is told so.
#[tokio::test]
async fn a_check_never_changes_whose_a_register_is() {
    let h = harness().await;
    let mut test = of_another(REG);
    test.production = false;
    h.ask(test).await;
    let trial = h.ask(reg(REG)).await;
    assert_eq!(
        h.licence(&trial).tax_number,
        TAX,
        "a test register has none"
    );
    let strangers = CheckRegister {
        dealer_named: Some("20000001".into()),
        ..of_another(REG)
    };
    for paid in [false, true] {
        if paid {
            extend(&h, 12).await;
        }
        let owners = h.ask(reg(REG)).await;
        assert_eq!(owners.notice, None);
        h.clock.advance(Duration::hours(1));
        let a = h.ask(strangers.clone()).await;
        assert_eq!((&a.licence, &a.dealer), (&owners.licence, &None), "{paid}");
        assert!(a.notice.unwrap().contains("іншим податковим номером"));
        let beside = h
            .count(
                "SELECT COUNT(*) FROM registers WHERE tax_number = '12345678' AND \
                 tax_number_asked = '99999999'",
            )
            .await;
        assert_eq!(beside, 1, "the number named is kept beside");
    }
    assert_eq!(h.count("SELECT COUNT(*) FROM clients").await, 1);
}

/// A trial a person gave again is begun by the owner's check, not by a stranger's.
#[tokio::test]
async fn a_check_with_another_tax_number_begins_no_trial() {
    let h = harness().await;
    h.ask(reg(REG)).await;
    h.clock.advance(Duration::days(15));
    trial_again(&h.st, "test", REG, "").await.unwrap();
    let a = h.ask(of_another(REG)).await;
    assert_eq!((a.state, a.licence), (RegisterState::None, None));
    assert_eq!(h.ask(reg(REG)).await.state, RegisterState::Trial);
}

#[tokio::test]
async fn a_thousand_checks_with_two_tax_numbers_leave_one_licence() {
    let h = harness().await;
    for n in 0..1000 {
        let (install_id, asked) = if n % 2 == 0 {
            ("gw", reg(REG))
        } else {
            ("stranger", of_another(REG))
        };
        let mut request = h.request(&[asked]);
        request.install_id = install_id.into();
        let ip = Some([192, 0, 2, (n % 20) as u8].into());
        prro_license_server::check::check(&h.st, &request, ip)
            .await
            .unwrap();
        h.clock.advance(Duration::minutes(1));
    }
    assert_eq!(h.count("SELECT COUNT(*) FROM licences").await, 1);
    assert_eq!(h.count("SELECT COUNT(*) FROM clients").await, 1);
}

#[tokio::test]
async fn the_logs_are_append_only_in_the_database_itself() {
    let h = harness().await;
    h.ask(reg(REG)).await;
    extend(&h, 1).await;
    for (table, column) in [
        ("terms", "fiscal_number"),
        ("licences", "fiscal_number"),
        ("audit", "action"),
    ] {
        for sql in [
            format!("UPDATE {table} SET {column} = 'x'"),
            format!("DELETE FROM {table}"),
        ] {
            let e = sqlx::query(&sql).execute(&h.st.pool).await.unwrap_err();
            assert!(e.to_string().contains("append-only"), "{sql}: {e}");
        }
    }
}
