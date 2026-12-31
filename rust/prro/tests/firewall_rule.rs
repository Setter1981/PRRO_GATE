//! The Windows firewall's rule for a register's network listener (`runtime::ingress::firewall`): what
//! `netsh` is told, word by word; that the action which turns the network on or off, or moves the port,
//! makes the rule and takes it away, writes down what came of it, and never depends on it; and
//! `prro doctor`'s line. `netsh` itself is a stand-in here: a run on Windows is not a test's.

mod admin_ui_common;
#[allow(dead_code)]
mod caller_stand;
mod common;
mod console_stand;
#[allow(dead_code)]
mod firewall_stand;
mod listener_stand;

use caller_stand::audited;
use console_stand::{Stand, FN};
use firewall_stand::{FakeNetsh, Way, PROGRAM};
use listener_stand::{free_port, served, stand_on};
use prro::admin_w4_z0::{
    caller_access, set_listener_by, set_network_by, FIREWALL_RULE_NOT_SET_EVENT,
    FIREWALL_RULE_SET_AUDIT_EVENT,
};
use prro::doctor::register_lines_behind;
use prro::runtime::ingress::firewall::{allow, command_line, forget, look, Firewall, Outcome};
use serde_json::json;

#[test]
fn netsh_is_told_in_separate_words() {
    assert_eq!(
        allow(18080, PROGRAM),
        [
            "advfirewall",
            "firewall",
            "add",
            "rule",
            "name=PRRO Gateway 18080",
            "dir=in",
            "action=allow",
            "protocol=TCP",
            "localport=18080",
            "remoteip=LocalSubnet",
            "profile=any",
            r"program=C:\Program Files\PRRO Gateway\prro.exe",
        ]
    );
    let rule = |verb| {
        [
            "advfirewall",
            "firewall",
            verb,
            "rule",
            "name=PRRO Gateway 18080",
        ]
    };
    assert_eq!(forget(18080), rule("delete"));
    assert_eq!(look(18080), rule("show"));
}

/// Whatever the port is, nothing but the two places it stands in differs.
#[test]
fn the_port_is_all_that_a_setting_gives() {
    let (one, other) = (allow(1024, PROGRAM), allow(65535, PROGRAM));
    let differ: Vec<_> = one.iter().zip(&other).filter(|(a, b)| a != b).collect();
    let differ: Vec<(&str, &str)> = differ
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    assert_eq!(
        differ,
        [
            ("name=PRRO Gateway 1024", "name=PRRO Gateway 65535"),
            ("localport=1024", "localport=65535"),
        ]
    );
}

#[test]
fn a_person_gets_a_line_to_paste() {
    assert_eq!(
        command_line(&allow(18080, PROGRAM)),
        "netsh advfirewall firewall add rule name=\"PRRO Gateway 18080\" dir=in action=allow \
         protocol=TCP localport=18080 remoteip=LocalSubnet profile=any \
         program=\"C:\\Program Files\\PRRO Gateway\\prro.exe\""
    );
    assert_eq!(
        command_line(&forget(18080)),
        "netsh advfirewall firewall delete rule name=\"PRRO Gateway 18080\""
    );
}

/// Here nothing is run and nothing is asked; the setting is changed all the same, with no row about a
/// firewall.
#[tokio::test]
async fn on_another_system_nothing_is_done() {
    let firewall = Firewall::of_this_system();
    assert_eq!(firewall.allow(18080).await, Outcome::NotWindows);
    assert_eq!(firewall.forget(18080).await, Outcome::NotWindows);
    assert_eq!(firewall.look(18080).await, None);
    assert_eq!(firewall.left_to_do(18080, true).await, None);

    let s = stand_on(free_port(), false).await;
    let (_fronts, listeners) = served(&s).await;
    for service in [None, Some(&listeners)] {
        let access = set_network_by(&s.cfg, s.db(), FN, true, None, service)
            .await
            .unwrap();
        assert!(access.settings.accept_network);
    }
    assert!(firewall_rows(&s).await.is_empty());
}

/// (event, actor, payload) of every row about the firewall, in order.
async fn firewall_rows(s: &Stand) -> Vec<(String, Option<String>, serde_json::Value)> {
    let rows: Vec<(String, String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT event_type, severity, entity_type, actor, event_payload_json FROM audit_log \
         WHERE event_type LIKE '%FIREWALL%' AND entity_id = ? ORDER BY audit_id",
    )
    .bind(FN)
    .fetch_all(s.db())
    .await
    .unwrap();
    rows.into_iter()
        .map(|(event, severity, entity, actor, payload)| {
            let expected = if event == FIREWALL_RULE_NOT_SET_EVENT {
                "WARNING"
            } else {
                "INFO"
            };
            assert_eq!((severity.as_str(), entity.as_str()), (expected, "operator"));
            (event, actor, serde_json::from_str(&payload).unwrap())
        })
        .collect()
}

#[tokio::test]
async fn the_rule_comes_and_goes_with_the_setting() {
    let port = free_port();
    let s = stand_on(port, false).await;
    let (_fronts, listeners) = served(&s).await;
    let netsh = FakeNetsh::new(Way::Obeys);
    let listeners = listeners.with_firewall(netsh.firewall());
    let network = |on| set_network_by(&s.cfg, s.db(), FN, on, Some("somebody"), Some(&listeners));

    network(true).await.unwrap();
    assert_eq!(netsh.changes(), [forget(port), allow(port, PROGRAM)]);
    // Asked again: still one rule.
    network(true).await.unwrap();
    assert_eq!(netsh.changes(), [forget(port), allow(port, PROGRAM)]);
    assert_eq!(netsh.rules(), [format!("name=PRRO Gateway {port}")]);
    network(false).await.unwrap();
    // There is none any more, and that is not a failure.
    network(false).await.unwrap();
    assert_eq!(netsh.changes(), [forget(port), forget(port)]);
    assert!(netsh.rules().is_empty());

    let row = |allowed: bool| {
        (
            FIREWALL_RULE_SET_AUDIT_EVENT.to_string(),
            Some("somebody".to_string()),
            json!({"fn": FN, "port": port, "allowed": allowed}),
        )
    };
    let rows = [row(true), row(true), row(false), row(false)];
    assert_eq!(firewall_rows(&s).await, rows);
}

#[tokio::test]
async fn the_rule_moves_with_the_port_of_a_register_on_the_network_only() {
    let (first, second, third) = (free_port(), free_port(), free_port());
    let s = stand_on(first, true).await;
    let (_fronts, listeners) = served(&s).await;
    let netsh = FakeNetsh::new(Way::Obeys);
    let listeners = listeners.with_firewall(netsh.firewall());
    let (main, secure) = (s.db(), s.app.db_secure());
    let service = Some(&listeners);
    let move_to = |port| set_listener_by(&s.cfg, main, secure, FN, Some(port), None, service);

    move_to(second).await.unwrap();
    assert!(netsh.changes().is_empty(), "this computer only: no rule");

    set_network_by(&s.cfg, main, FN, true, None, Some(&listeners))
        .await
        .unwrap();
    netsh.changes();
    move_to(third).await.unwrap();
    assert_eq!(
        netsh.changes(),
        [forget(second), forget(third), allow(third, PROGRAM)]
    );
    assert_eq!(netsh.rules(), [format!("name=PRRO Gateway {third}")]);
}

/// No rights, or no `netsh` at all: the setting stands, one Warning says what a person can run.
#[tokio::test]
async fn a_firewall_that_refuses_changes_nothing_about_the_setting() {
    let port = free_port();
    let s = stand_on(port, false).await;
    let (_fronts, listeners) = served(&s).await;
    let netsh = FakeNetsh::new(Way::NoRights);
    let listeners = listeners.with_firewall(netsh.firewall());
    let add = command_line(&allow(port, PROGRAM));
    let delete = command_line(&forget(port));

    for (way, why) in [
        (Way::NoRights, "netsh ended with code 1"),
        (Way::Absent, "program not found"),
    ] {
        netsh.now(way);
        let access = set_network_by(&s.cfg, s.db(), FN, true, None, Some(&listeners))
            .await
            .unwrap();
        assert!(access.settings.accept_network);
        let now = caller_access(&s.cfg, s.db(), FN).await.unwrap();
        assert!(now.settings.accept_network, "the setting stands");
        assert!(!listeners.in_force(FN).unwrap().at.ip().is_loopback());
        let rows = firewall_rows(&s).await;
        let payload = json!({"fn": FN, "port": port, "allowed": true, "why": why, "command": add});
        let expected = (FIREWALL_RULE_NOT_SET_EVENT.to_string(), None, payload);
        assert_eq!(rows.last(), Some(&expected));
        let left = listeners.firewall().left_to_do(port, true).await;
        assert_eq!(left.as_deref(), Some(add.as_str()));
    }

    // The rule is there and may not be taken away.
    netsh.now(Way::Obeys);
    listeners.firewall().allow(port).await;
    netsh.now(Way::NoRights);
    set_network_by(&s.cfg, s.db(), FN, false, None, Some(&listeners))
        .await
        .unwrap();
    let now = caller_access(&s.cfg, s.db(), FN).await.unwrap();
    assert!(!now.settings.accept_network);
    let told = audited(s.db(), FN, FIREWALL_RULE_NOT_SET_EVENT).await;
    assert_eq!(told.len(), 3);
    assert_eq!(told[2]["command"], delete.as_str());
    let left = listeners.firewall().left_to_do(port, false).await;
    assert_eq!(left.as_deref(), Some(delete.as_str()));
}

#[tokio::test]
async fn doctor_says_whether_the_rule_is_there_and_changes_nothing() {
    let port = free_port();
    let s = stand_on(port, false).await;
    let netsh = FakeNetsh::new(Way::Obeys);
    let firewall = netsh.firewall();
    let lines = || async {
        let lines = register_lines_behind(&s.cfg, s.db(), &firewall).await;
        lines.unwrap()[1..].to_vec()
    };
    assert_eq!(lines().await, [""; 0], "this computer only");

    set_network_by(&s.cfg, s.db(), FN, true, None, None)
        .await
        .unwrap();
    let add = command_line(&allow(port, PROGRAM));
    let missing = format!(
        "[WARN] register {FN}: Windows Firewall has no rule for port {port}, other computers may \
         not get through; as administrator: {add}"
    );
    assert_eq!(lines().await, [missing]);
    assert!(netsh.changes().is_empty(), "it only looks");

    firewall.allow(port).await;
    let there = format!("[OK]  register {FN}: Windows Firewall has the rule for port {port}");
    assert_eq!(lines().await, [there]);
    netsh.now(Way::Absent);
    let not_known = lines().await.remove(0);
    assert!(not_known.contains("could not be asked"), "{not_known}");
    assert!(not_known.ends_with(&add), "{not_known}");
}
