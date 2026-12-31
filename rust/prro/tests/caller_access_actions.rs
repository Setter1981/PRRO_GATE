//! The operator's actions about who may call a register (`admin_w4_z0`, migration 061): what each
//! writes and audits, what each refuses with nothing written, the command line as a person types it,
//! and `prro doctor`'s line. What they mean for a request is `ingress_callers.rs`.

mod admin_ui_common;
#[allow(dead_code)]
mod caller_stand;
mod common;
mod console_stand;

use std::net::SocketAddr;
use std::path::PathBuf;

use caller_stand::{add_register, audited, OTHER_FN};
use console_stand::{config_toml, stand_from, Stand, FN};
use prro::admin_w4_z0::{
    add_caller_key_by, caller_access, on_or_off, revoke_caller_key_by, set_caller_key_required_by,
    set_network_by, set_origins_by, CfgAdminError, CALLER_KEY_ADDED_AUDIT_EVENT,
    CALLER_KEY_REQUIRED_AUDIT_EVENT, CALLER_KEY_REVOKED_AUDIT_EVENT, MAX_LABEL_CHARS, MAX_ORIGINS,
    NETWORK_AUDIT_EVENT, ORIGINS_AUDIT_EVENT,
};
use prro::db::repositories::ingress_callers::{live_key_hashes, CallerSettings, MAX_LIVE_KEYS};
use prro::runtime::ingress::callers::key_sha256;
use prro::runtime::page_listeners::bind_address;
use serde_json::json;

/// A gateway whose settings are also a file, for the command line.
async fn stand() -> (Stand, PathBuf) {
    let s = stand_from(false, |dir| {
        let text = config_toml(dir);
        std::fs::write(dir.join("prro.toml"), &text).unwrap();
        text
    })
    .await;
    let path = s.dir.path().join("prro.toml");
    (s, path)
}

async fn all_events(s: &Stand) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type LIKE 'ADMIN_FN_%'")
        .fetch_one(s.db())
        .await
        .unwrap()
}

#[tokio::test]
async fn each_change_is_in_force_and_written_down_with_what_was_before() {
    let (s, _) = stand().await;
    let db = s.db();
    let start = caller_access(&s.cfg, db, FN).await.unwrap();
    assert_eq!(start.settings, CallerSettings::default());
    assert_eq!(start.answers_at, Some("127.0.0.1:18555".parse().unwrap()));

    let on = set_network_by(&s.cfg, db, FN, true, Some("somebody"), None)
        .await
        .unwrap();
    assert_eq!(on.answers_at, Some("0.0.0.0:18555".parse().unwrap()));
    assert!(on.settings.accept_network && !on.settings.key_required);
    set_caller_key_required_by(db, FN, true, None)
        .await
        .unwrap();
    let off = set_network_by(&s.cfg, db, FN, false, None, None)
        .await
        .unwrap();
    assert_eq!(off.answers_at, start.answers_at);
    assert!(off.settings.key_required, "each setting by itself");
    set_caller_key_required_by(db, FN, false, None)
        .await
        .unwrap();
    assert_eq!(
        audited(db, FN, NETWORK_AUDIT_EVENT).await,
        [
            json!({"fn": FN, "accept_network": true, "previous": false}),
            json!({"fn": FN, "accept_network": false, "previous": true}),
        ]
    );
    assert_eq!(
        audited(db, FN, CALLER_KEY_REQUIRED_AUDIT_EVENT).await,
        [
            json!({"fn": FN, "key_required": true, "previous": false}),
            json!({"fn": FN, "key_required": false, "previous": true}),
        ]
    );
    let who: (String, String, Option<String>) = sqlx::query_as(
        "SELECT entity_type, severity, actor FROM audit_log WHERE event_type = ? \
         ORDER BY audit_id LIMIT 1",
    )
    .bind(NETWORK_AUDIT_EVENT)
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(
        who,
        ("operator".into(), "INFO".into(), Some("somebody".into()))
    );
}

/// The key is told once: the ledger has its hash, the audit row its id and label.
#[tokio::test]
async fn a_key_is_told_once_and_its_id_is_never_given_again() {
    let (s, _) = stand().await;
    let db = s.db();
    let made = add_caller_key_by(db, FN, "  Каса 2, 1С  ", None)
        .await
        .unwrap();
    assert_eq!(made.key_id, "k1");
    let hex = made.key.strip_prefix("prro_").expect("says what it is");
    assert!(
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "32 bytes"
    );
    assert_eq!(
        live_key_hashes(db, FN).await.unwrap(),
        [key_sha256(&made.key)]
    );
    assert_eq!(
        audited(db, FN, CALLER_KEY_ADDED_AUDIT_EVENT).await,
        [json!({"fn": FN, "key_id": "k1", "label": "Каса 2, 1С"})]
    );

    for n in 2..=MAX_LIVE_KEYS {
        let next = add_caller_key_by(db, FN, "next", None).await.unwrap();
        assert_eq!(next.key_id, format!("k{n}"));
        assert_ne!(next.key, made.key);
    }
    let label = revoke_caller_key_by(db, FN, "k1", None).await.unwrap();
    assert_eq!(label, "Каса 2, 1С");
    assert_eq!(
        audited(db, FN, CALLER_KEY_REVOKED_AUDIT_EVENT).await,
        [json!({"fn": FN, "key_id": "k1", "label": "Каса 2, 1С"})]
    );
    let ninth = add_caller_key_by(db, FN, "ninth", None).await.unwrap();
    assert_eq!(ninth.key_id, "k9");
    let access = caller_access(&s.cfg, db, FN).await.unwrap();
    assert_eq!((access.keys.len(), access.live_keys()), (9, MAX_LIVE_KEYS));
    assert!(access.keys[0].revoked_at.is_some());
}

/// Refused, by its own name, with nothing written — no setting, no key, no audit row.
#[tokio::test]
async fn what_is_refused_changes_nothing() {
    let (s, _) = stand().await;
    let db = s.db();
    add_register(&s.app, OTHER_FN).await;
    add_caller_key_by(db, OTHER_FN, "another register's", None)
        .await
        .unwrap();
    let first = add_caller_key_by(db, OTHER_FN, "k2 of it", None)
        .await
        .unwrap();
    assert_eq!(first.key_id, "k2");
    add_caller_key_by(db, FN, "till", None).await.unwrap();
    let shop = ["https://shop.example".to_string()];
    set_origins_by(db, FN, &shop, None).await.unwrap();
    set_network_by(&s.cfg, db, FN, true, None, None)
        .await
        .unwrap();
    let (before, events) = (
        caller_access(&s.cfg, db, FN).await.unwrap(),
        all_events(&s).await,
    );

    let off = set_caller_key_required_by(db, FN, false, None).await;
    assert!(matches!(off, Err(CfgAdminError::KeyRequiredOnNetwork(_))));
    for label in ["", "  ", "a\nb", &"й".repeat(MAX_LABEL_CHARS + 1)] {
        let refused = add_caller_key_by(db, FN, label, None).await;
        assert!(
            matches!(refused, Err(CfgAdminError::InvalidCallerKeyLabel)),
            "{label:?}"
        );
    }
    // Another register's key, one that never was, and the id written otherwise.
    for id in ["k2", "k7", "K1", ""] {
        let refused = revoke_caller_key_by(db, FN, id, None).await;
        assert!(
            matches!(refused, Err(CfgAdminError::CallerKeyNotFound(..))),
            "{id}"
        );
    }
    for origin in ["*", "shop.example", "https://shop.example/till", "null", ""] {
        let given = ["https://good.example".to_string(), origin.to_string()];
        let refused = set_origins_by(db, FN, &given, None).await;
        assert!(
            matches!(refused, Err(CfgAdminError::InvalidOrigin(ref o, _)) if o == origin),
            "{origin}"
        );
    }
    let many: Vec<String> = (0..=MAX_ORIGINS)
        .map(|n| format!("https://shop{n}.example"))
        .collect();
    assert!(matches!(
        set_origins_by(db, FN, &many, None).await,
        Err(CfgAdminError::TooManyOrigins(n)) if n == MAX_ORIGINS + 1
    ));
    let nobody = add_caller_key_by(db, "4999999999", "till", None).await;
    assert!(nobody.is_err());
    assert_eq!(caller_access(&s.cfg, db, FN).await.unwrap(), before);
    assert_eq!(all_events(&s).await, events);

    // At the limits: accepted.
    add_caller_key_by(db, FN, &"й".repeat(MAX_LABEL_CHARS), None)
        .await
        .unwrap();
    set_origins_by(db, FN, &many[..MAX_ORIGINS], None)
        .await
        .unwrap();
    revoke_caller_key_by(db, FN, "k1", None).await.unwrap();
    let twice = revoke_caller_key_by(db, FN, "k1", None).await;
    assert!(matches!(twice, Err(CfgAdminError::CallerKeyNotFound(..))));
}

#[tokio::test]
async fn the_list_of_pages_is_replaced_whole_and_kept_as_browsers_write_it() {
    let (s, _) = stand().await;
    let db = s.db();
    let given = [
        "HTTPS://Shop.Example:443".to_string(),
        "http://192.0.2.7:8080".to_string(),
        "https://shop.example".to_string(),
    ];
    let kept = set_origins_by(db, FN, &given, None).await.unwrap();
    assert_eq!(kept, ["https://shop.example", "http://192.0.2.7:8080"]);
    let other = ["https://other.example".to_string()];
    set_origins_by(db, FN, &other, None).await.unwrap();
    let access = caller_access(&s.cfg, db, FN).await.unwrap();
    assert_eq!(access.settings.allowed_origins, other);
    assert!(set_origins_by(db, FN, &[], None).await.unwrap().is_empty());
    assert_eq!(
        audited(db, FN, ORIGINS_AUDIT_EVENT).await,
        [
            json!({"fn": FN, "origins": kept, "previous": []}),
            json!({"fn": FN, "origins": other, "previous": kept}),
            json!({"fn": FN, "origins": [], "previous": other}),
        ]
    );
}

/// One action on [`FN`], as the command line and the settings page call it.
#[derive(Debug)]
enum Do {
    Network(bool),
    KeyRequired(bool),
    Origins(&'static [&'static str]),
    AddKey,
    RevokeKey,
}

async fn done(s: &Stand, action: &Do) -> Result<(), CfgAdminError> {
    let db = s.db();
    match action {
        Do::Network(on) => set_network_by(&s.cfg, db, FN, *on, None, None)
            .await
            .map(drop),
        Do::KeyRequired(on) => set_caller_key_required_by(db, FN, *on, None).await,
        Do::Origins(listed) => {
            let listed: Vec<String> = listed.iter().map(|o| o.to_string()).collect();
            set_origins_by(db, FN, &listed, None).await.map(drop)
        }
        Do::AddKey => add_caller_key_by(db, FN, "next", None).await.map(drop),
        Do::RevokeKey => revoke_caller_key_by(db, FN, "k1", None).await.map(drop),
    }
}

/// A register the tax service no longer holds still answers its status and prints its receipts: what
/// lets more callers in is refused with nothing written, what takes access away is done.
#[tokio::test]
async fn on_a_deregistered_register_access_is_only_taken_away() {
    const A: &str = "https://a.example";
    const B: &str = "https://b.example";
    const C: &str = "https://c.example";
    let (s, _) = stand().await;
    let db = s.db();
    add_caller_key_by(db, FN, "till", None).await.unwrap();
    done(&s, &Do::Network(true)).await.unwrap();
    done(&s, &Do::Origins(&[A, B])).await.unwrap();
    sqlx::query("UPDATE node_state SET mode = 'DEREGISTERED' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(db)
        .await
        .unwrap();
    // In this order: what is refused is asked for before and after the access was taken away.
    for (action, allowed) in [
        (Do::Network(true), false),
        (Do::KeyRequired(false), false),
        (Do::AddKey, false),
        (Do::Origins(&[A, B, C]), false),
        (Do::Origins(&[A, C]), false),
        (Do::Origins(&[C]), false),
        (Do::Origins(&[B, A]), true),
        (Do::Origins(&[B]), true),
        (Do::Origins(&[A]), false),
        (Do::Origins(&[]), true),
        (Do::KeyRequired(true), true),
        (Do::Network(false), true),
        (Do::KeyRequired(false), false),
        (Do::Network(true), false),
        (Do::RevokeKey, true),
        (Do::AddKey, false),
    ] {
        let before = caller_access(&s.cfg, db, FN).await.unwrap();
        let events = all_events(&s).await;
        let result = done(&s, &action).await;
        if allowed {
            result.unwrap_or_else(|e| panic!("{action:?} only takes away: {e}"));
            assert_eq!(all_events(&s).await, events + 1, "{action:?}");
            continue;
        }
        let refused = result.expect_err("it lets more callers in");
        assert!(
            matches!(refused, CfgAdminError::RegisterDeregistered(_)),
            "{action:?}: {refused}"
        );
        assert_eq!(refused.exit_code(), 65, "{action:?}");
        assert!(refused.to_string().contains("REGISTER_DEREGISTERED"));
        let after = caller_access(&s.cfg, db, FN).await.unwrap();
        assert_eq!(after, before, "{action:?}");
        assert_eq!(all_events(&s).await, events, "{action:?}");
    }
    let last = caller_access(&s.cfg, db, FN).await.unwrap();
    assert_eq!(
        last.settings,
        CallerSettings {
            key_required: true,
            ..CallerSettings::default()
        }
    );
    assert_eq!(last.live_keys(), 0);
}

/// `prro <args>` beside the running gateway: the exit code and what it printed.
async fn prro(args: &[&str]) -> (i32, String) {
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(args)
        .output()
        .await
        .expect("prro runs");
    let text = [out.stdout, out.stderr].concat();
    (
        out.status.code().expect("an exit code"),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn the_command_line_does_what_the_runbook_says() {
    let (s, path) = stand().await;
    // The mark a serving gateway holds: a settings command may work beside it.
    let _serving = prro::runtime::singleton::acquire_serving(&s.cfg.database.db_path)
        .expect("the service's mark");
    let config = path.to_str().unwrap();
    let (code, said) = prro(&["admin", "set-network", FN, "on", "--config", config]).await;
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("0.0.0.0:18555"), "{said}");
    assert!(said.contains("nobody is served"), "no key yet: {said}");

    let add = [
        "admin",
        "caller-key",
        "add",
        FN,
        "--label",
        "till 2",
        "--config",
        config,
    ];
    let (code, said) = prro(&add).await;
    assert_eq!(code, 0, "{said}");
    let key = said
        .split_whitespace()
        .find(|w| w.starts_with("prro_"))
        .unwrap_or_else(|| panic!("the key: {said}"));
    assert_eq!(
        live_key_hashes(s.db(), FN).await.unwrap(),
        [key_sha256(key)]
    );
    let (code, listed) = prro(&["admin", "caller-key", "list", FN, "--config", config]).await;
    assert_eq!(code, 0, "{listed}");
    assert!(listed.contains("k1\tlive") && listed.contains("till 2"));
    assert!(!listed.contains(key) && !listed.contains(&key_sha256(key)));
    let (code, said) = prro(&["admin", "set-network", FN, "on", "--config", config]).await;
    assert_eq!(code, 0, "{said}");
    assert!(!said.contains("nobody is served"), "{said}");

    let off = [
        "admin",
        "set-caller-key-required",
        FN,
        "off",
        "--config",
        config,
    ];
    let (code, said) = prro(&off).await;
    assert_eq!(code, 64, "{said}");
    assert!(said.contains("CALLER_KEY_REQUIRED_ON_NETWORK"), "{said}");
    let origins = [
        "admin",
        "set-origins",
        FN,
        "https://shop.example",
        "http://192.0.2.7:8080",
        "--config",
        config,
    ];
    let (code, said) = prro(&origins).await;
    assert_eq!(code, 0, "{said}");
    let access = caller_access(&s.cfg, s.db(), FN).await.unwrap();
    assert_eq!(access.settings.allowed_origins, origins[3..5]);
    for (args, wanted) in [
        (vec!["set-network", FN, "yes"], 64),
        (vec!["set-origins", FN, "shop.example"], 64),
        (vec!["caller-key", "revoke", FN, "k9"], 64),
        (vec!["caller-key", "revoke", FN, "k1"], 0),
        (vec!["set-network", FN, "off"], 0),
        (vec!["set-caller-key-required", FN, "on"], 0),
        (vec!["set-origins", FN], 0),
    ] {
        let all = [vec!["admin"], args.clone(), vec!["--config", config]].concat();
        let (code, said) = prro(&all).await;
        assert_eq!(code, wanted, "{args:?}: {said}");
    }
    let access = caller_access(&s.cfg, s.db(), FN).await.unwrap();
    assert_eq!(
        access.settings,
        CallerSettings {
            key_required: true,
            ..CallerSettings::default()
        }
    );
    assert_eq!(access.live_keys(), 0);
}

#[test]
fn on_and_off_and_nothing_else() {
    assert!(matches!(on_or_off("on"), Ok(true)));
    assert!(matches!(on_or_off("off"), Ok(false)));
    for other in ["", "ON", "1", "true", "yes"] {
        assert!(on_or_off(other).is_err(), "{other}");
    }
}

/// One line per register: the address in force by the settings, whether a key is asked for, how many
/// live keys there are.
#[tokio::test]
async fn doctor_says_where_a_register_answers_and_what_it_asks() {
    let (s, _) = stand().await;
    let db = s.db();
    add_register(&s.app, OTHER_FN).await;
    let lines = || async { prro::doctor::register_lines(&s.cfg, db).await.unwrap() };
    assert_eq!(
        lines().await,
        [
            format!(
                "[OK]  register {FN}: answers at 127.0.0.1:18555, a caller's key is not required, \
                 live keys: 0"
            ),
            format!(
                "[OK]  register {OTHER_FN}: has no listener, a caller's key is not required, live \
                 keys: 0"
            ),
        ]
    );
    set_network_by(&s.cfg, db, FN, true, None, None)
        .await
        .unwrap();
    assert_eq!(
        lines().await[0],
        format!(
            "[WARN] register {FN}: answers at 0.0.0.0:18555, a caller's key is required, live keys: \
             0 — nobody is served until a key is made"
        )
    );
    for label in ["till 1", "till 2"] {
        add_caller_key_by(db, FN, label, None).await.unwrap();
    }
    revoke_caller_key_by(db, FN, "k1", None).await.unwrap();
    assert_eq!(
        lines().await[0],
        format!(
            "[OK]  register {FN}: answers at 0.0.0.0:18555, a caller's key is required, live keys: 1"
        )
    );
}

/// The one place that widens an address: the port stays, the family stays.
#[test]
fn an_address_is_widened_only_by_the_setting() {
    for (own, on_network) in [
        ("127.0.0.1:18080", "0.0.0.0:18080"),
        ("[::1]:18080", "[::]:18080"),
    ] {
        let own: SocketAddr = own.parse().unwrap();
        assert_eq!(bind_address(own, false), own);
        assert_eq!(bind_address(own, true), on_network.parse().unwrap());
    }
}
