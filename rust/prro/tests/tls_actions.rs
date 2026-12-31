//! The operator's actions about HTTPS on a register's listener (`admin_tls`): the certificate made, the
//! person's own installed after a check, renewed with the old one kept, exported without its key; what
//! each writes down and what each refuses with nothing changed; the command line as a person types it,
//! and `prro doctor`'s line. What the listener does with them is `tls_listener.rs`.

mod admin_ui_common;
#[allow(dead_code)]
mod caller_stand;
mod common;
mod console_stand;

use std::path::{Path, PathBuf};

use caller_stand::audited;
use chrono::{Duration, Utc};
use console_stand::{config_toml, stand_from, Stand, FN};
use prro::admin_tls::{
    export_cert, renew_by, tls_off_by, tls_on_by, tls_state, use_files_by,
    CERTIFICATE_INSTALLED_AUDIT_EVENT, CERTIFICATE_MADE_AUDIT_EVENT, TLS_AUDIT_EVENT,
};
use prro::admin_w4_z0::CfgAdminError;
use prro::runtime::ingress::tls::{make, names, About, Files, Wrong};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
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

fn files(s: &Stand) -> Files {
    Files::of(s.db(), FN)
}

fn text(file: &Path) -> String {
    std::fs::read_to_string(file).unwrap()
}

/// The secret number of an ECDSA P-256 key file, the 32 bytes no other file may hold.
fn secret_of(key: &Path) -> Vec<u8> {
    let key = PrivateKeyDer::from_pem_slice(text(key).as_bytes()).unwrap();
    let der = key.secret_der();
    let before = [0x02, 0x01, 0x01, 0x04, 0x20];
    let at = der.windows(5).position(|w| w == before).expect("P-256") + 5;
    der[at..at + 32].to_vec()
}

/// `text` is certificates, one after another, and nothing else — of `secret` not a trace.
#[track_caller]
fn public_only(text: &str, secret: &[u8]) {
    assert_eq!(
        text.matches("-----BEGIN ").count(),
        text.matches("-----BEGIN CERTIFICATE-----").count(),
        "{text}"
    );
    assert!(text.starts_with("-----BEGIN CERTIFICATE-----"));
    assert!(text.ends_with("-----END CERTIFICATE-----\n"));
    let mut n = 0;
    for certificate in CertificateDer::pem_slice_iter(text.as_bytes()) {
        let certificate = certificate.unwrap();
        assert!(!certificate.windows(32).any(|w| w == secret));
        n += 1;
    }
    assert!(n > 0);
}

/// All that lies in the register's `tls` folder and the ledger's audit rows, for "nothing changed".
async fn all(s: &Stand) -> (Vec<(PathBuf, String)>, i64, bool) {
    let mut found: Vec<_> = std::fs::read_dir(files(s).folder)
        .into_iter()
        .flatten()
        .map(|f| f.unwrap().path())
        .map(|f| (f.clone(), text(&f)))
        .collect();
    found.sort();
    let rows = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
        .fetch_one(s.db())
        .await
        .unwrap();
    let on = tls_state(&s.cfg, s.db(), FN).await.unwrap().on;
    (found, rows, on)
}

fn told(about: &About, more: serde_json::Value) -> serde_json::Value {
    let mut row = json!({
        "fn": FN,
        "fingerprint": about.fingerprint,
        "names": about.names,
        "valid_until": about.valid_until.format("%Y-%m-%d").to_string(),
        "self_made": about.self_made,
    });
    for (key, value) in more.as_object().unwrap() {
        row[key] = value.clone();
    }
    row
}

/// Turned on for the first time: a certificate for this computer's names and those given, 10 years,
/// beside the database, for the service's own eyes. Turned off and on again: the same one.
#[tokio::test]
async fn the_first_on_makes_a_certificate_and_the_next_uses_it() {
    let (s, _) = stand().await;
    let db = s.db();
    let given = ["Till.Shop.Example".to_string(), "[2001:DB8::7]".to_string()];
    let made = tls_on_by(db, FN, &given, Some("somebody"), None)
        .await
        .unwrap();
    for name in [
        "localhost",
        "127.0.0.1",
        "::1",
        "till.shop.example",
        "2001:db8::7",
    ] {
        assert!(made.names.iter().any(|n| n == name), "{:?}", made.names);
    }
    assert!(made.self_made);
    let years = (made.valid_until - Utc::now()).num_days();
    assert!((3650..=3653).contains(&years), "{years}");
    assert!(made.valid_from < Utc::now() - Duration::hours(1));
    let files = files(&s);
    assert_eq!(files.folder, s.dir.path().join("tls"));
    assert_eq!(files.cert, files.folder.join(format!("{FN}.crt")));
    assert_eq!(files.key, files.folder.join(format!("{FN}.key")));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |f: &Path| std::fs::metadata(f).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&files.folder), mode(&files.key)), (0o700, 0o600));
    }
    let subject = x509_cert::Certificate::load_pem_chain(text(&files.cert).as_bytes()).unwrap();
    let subject = subject[0].tbs_certificate.subject.to_string();
    assert_eq!(subject, format!("CN=PRRO gateway register listener {FN}"));

    tls_off_by(db, FN, None, None).await.unwrap();
    assert!(!tls_state(&s.cfg, db, FN).await.unwrap().on);
    let again = tls_on_by(db, FN, &given[..1], None, None).await.unwrap();
    assert_eq!(again, made);
    let state = tls_state(&s.cfg, db, FN).await.unwrap();
    assert_eq!(state.url.as_deref(), Some("https://127.0.0.1:18555"));
    assert_eq!(state.certificate.unwrap().unwrap(), made);

    assert_eq!(
        audited(db, FN, CERTIFICATE_MADE_AUDIT_EVENT).await,
        [told(&made, json!({}))]
    );
    assert_eq!(
        audited(db, FN, TLS_AUDIT_EVENT).await,
        [
            told(&made, json!({"on": true})),
            json!({"fn": FN, "on": false, "fingerprint": made.fingerprint}),
            told(&made, json!({"on": true})),
        ]
    );
    let actors: Vec<Option<String>> =
        sqlx::query_scalar("SELECT actor FROM audit_log WHERE event_type LIKE 'ADMIN_FN_TLS%'")
            .fetch_all(db)
            .await
            .unwrap();
    let somebody = Some("somebody".to_string());
    assert_eq!(actors, [somebody.clone(), somebody, None, None]);
}

/// The key is nowhere but in its file: not in what is exported, not in the certificate's file, not in
/// the ledger — also when a person's certificate file had the key in it.
#[tokio::test]
async fn the_key_never_leaves_its_file() {
    let (s, _) = stand().await;
    let db = s.db();
    let files = files(&s);
    let out = |n: u8| s.dir.path().join(format!("exported-{n}.pem"));
    let nothing_yet = export_cert(db, FN, &out(0)).await;
    assert!(matches!(
        nothing_yet,
        Err(CfgAdminError::Certificate(Wrong::Missing(_)))
    ));
    assert!(!out(0).exists());

    let made = tls_on_by(db, FN, &[], None, None).await.unwrap();
    let exported = export_cert(db, FN, &out(1)).await.unwrap();
    assert_eq!(exported, made);
    public_only(&text(&out(1)), &secret_of(&files.key));
    let twice = export_cert(db, FN, &out(1)).await;
    assert!(matches!(twice, Err(CfgAdminError::CertificateFile(..))));

    // A person's file as many tools write it: the key first, then the certificate.
    let own = make("4000000099", &names(&[]), Utc::now()).unwrap();
    let other = Files::of(db, "4000000099");
    other.put(&own).unwrap();
    let both = s.dir.path().join("both.pem");
    let whole = format!("{}{}", text(&other.key), text(&other.cert));
    std::fs::write(&both, &whole).unwrap();
    use_files_by(db, FN, &both, &both, None, None)
        .await
        .unwrap();
    let secret = secret_of(&files.key);
    assert_eq!(secret, secret_of(&other.key));
    export_cert(db, FN, &out(2)).await.unwrap();
    public_only(&text(&out(2)), &secret);
    public_only(&text(&files.cert), &secret);
    // One put there by hand is exported without its key too.
    std::fs::write(&files.cert, &whole).unwrap();
    export_cert(db, FN, &out(3)).await.unwrap();
    public_only(&text(&out(3)), &secret);

    let rows: Vec<String> = sqlx::query_scalar("SELECT event_payload_json FROM audit_log")
        .fetch_all(db)
        .await
        .unwrap();
    let state = format!("{:?}", tls_state(&s.cfg, db, FN).await.unwrap());
    let doctor = prro::doctor::register_lines(&s.cfg, db).await.unwrap();
    let key_text = text(&files.key);
    let key_lines = key_text.lines().filter(|l| !l.starts_with("-----"));
    for line in key_lines {
        assert!(rows.iter().all(|r| !r.contains(line)));
        assert!(!state.contains(line) && !doctor.concat().contains(line));
    }
}

/// Only one that serves is taken: each fault by its own words, and nothing of what the register had is
/// touched.
#[tokio::test]
async fn a_persons_own_files_are_checked_before_they_are_taken() {
    let (s, _) = stand().await;
    let db = s.db();
    let had = tls_on_by(db, FN, &[], None, None).await.unwrap();
    let dir = s.dir.path();
    let own = |name: &str, from: chrono::DateTime<Utc>| {
        let files = Files::of(db, name);
        files
            .put(&make(name, &names(&[]), from).unwrap())
            .unwrap();
        files
    };
    let now = Utc::now();
    let (good, other) = (own("own", now), own("other", now));
    let ended = own("ended", now - Duration::days(366 * 11));
    let not_yet = own("not-yet", now + Duration::days(3));
    let file = |name: &str, text: &str| {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        path
    };
    let absent = dir.join("absent.pem");
    let empty = file("empty.pem", "");
    let begun: Vec<String> = text(&good.cert)
        .lines()
        .take(4)
        .map(String::from)
        .collect();
    let cut = format!("{}\n-----END CERTIFICATE-----\n", begun.join("\n"));
    let cut = file("cut.pem", &cut);
    let chain_cut = file(
        "chain.pem",
        &format!(
            "{}-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
            text(&good.cert)
        ),
    );
    let locked = file(
        "locked.pem",
        "-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----\n",
    );

    let before = all(&s).await;
    for (cert, key, said) in [
        (&absent, &good.key, "absent.pem is missing"),
        (&good.cert, &absent, "absent.pem is missing"),
        (&empty, &good.key, "holds no certificate"),
        (&good.key, &good.key, "holds no certificate"),
        (&cut, &good.key, "certificate 1 in"),
        (&chain_cut, &good.key, "certificate 2 in"),
        (&good.cert, &good.cert, "holds no private key"),
        (&good.cert, &locked, "holds no private key"),
        (&good.cert, &other.key, "do not belong together"),
        (&ended.cert, &ended.key, "the certificate ended on"),
        (
            &not_yet.cert,
            &not_yet.key,
            "the certificate is valid only from",
        ),
    ] {
        let refused = use_files_by(db, FN, cert, key, None, None)
            .await
            .expect_err(said);
        let words = refused.to_string();
        assert!(words.contains(said), "{said}: {words}");
        assert!(words.contains("TLS_CERTIFICATE_REFUSED"), "{words}");
        assert_eq!(refused.exit_code(), 64);
        assert_eq!(all(&s).await, before, "{said}");
    }

    // A chain: the register's own certificate first, all of it kept.
    let chain = file(
        "whole.pem",
        &format!("{}{}", text(&good.cert), text(&other.cert)),
    );
    let taken = use_files_by(db, FN, &chain, &good.key, Some("somebody"), None)
        .await
        .unwrap();
    assert_eq!(taken, good.about().unwrap());
    let files = files(&s);
    assert_eq!(text(&files.cert), text(&chain));
    assert_eq!(secret_of(&files.key), secret_of(&good.key));
    assert_eq!(
        audited(db, FN, CERTIFICATE_INSTALLED_AUDIT_EVENT).await,
        [told(&taken, json!({"previous": had.fingerprint}))]
    );
}

/// A certificate that is there is never written over unasked: not when it cannot be used, not when it
/// lacks a name.
#[tokio::test]
async fn on_refuses_a_certificate_it_cannot_use_as_it_is() {
    let (s, _) = stand().await;
    let db = s.db();
    tls_on_by(db, FN, &[], None, None).await.unwrap();
    tls_off_by(db, FN, None, None).await.unwrap();
    let files = files(&s);
    let before = all(&s).await;

    let more = ["till.shop.example".to_string()];
    let lacks = tls_on_by(db, FN, &more, None, None).await;
    assert!(
        matches!(&lacks, Err(CfgAdminError::CertificateLacksNames(n)) if n == "till.shop.example")
    );
    let wrong = ["till:18080".to_string()];
    for result in [
        tls_on_by(db, FN, &wrong, None, None).await,
        renew_by(db, FN, &wrong, None, None).await,
    ] {
        assert!(matches!(
            result,
            Err(CfgAdminError::Certificate(Wrong::Name(_)))
        ));
    }
    let nobody = tls_on_by(db, "4999999999", &[], None, None).await;
    assert!(nobody.is_err());
    assert_eq!(all(&s).await, before);

    // A key without its certificate is not "none".
    std::fs::remove_file(&files.cert).unwrap();
    let before = all(&s).await;
    let broken = tls_on_by(db, FN, &[], None, None).await;
    assert!(matches!(
        broken,
        Err(CfgAdminError::OwnCertificate(Wrong::Missing(_)))
    ));
    assert_eq!(all(&s).await, before);
}

/// A new one in its place, for the same names; the one before is kept beside, and only that one.
#[tokio::test]
async fn renewing_keeps_the_old_one_once_and_its_names() {
    let (s, _) = stand().await;
    let db = s.db();
    let given = ["till.shop.example".to_string()];
    let first = tls_on_by(db, FN, &given, None, None).await.unwrap();
    let files = files(&s);
    let old = |file: &Path| PathBuf::from(format!("{}.old", file.display()));
    let mut before = (text(&files.cert), text(&files.key));
    let mut fingerprint = first.fingerprint.clone();
    for _ in 0..2 {
        let next = renew_by(db, FN, &[], None, None).await.unwrap();
        assert_ne!(next.fingerprint, fingerprint);
        assert_eq!(next.names, first.names, "for the same names");
        assert_eq!((text(&old(&files.cert)), text(&old(&files.key))), before);
        assert_ne!(text(&files.key), before.1);
        let rows = audited(db, FN, CERTIFICATE_MADE_AUDIT_EVENT).await;
        let row = told(&next, json!({"previous": fingerprint}));
        assert_eq!(rows.last(), Some(&row));
        before = (text(&files.cert), text(&files.key));
        fingerprint = next.fingerprint;
    }
    assert_eq!(std::fs::read_dir(&files.folder).unwrap().count(), 4);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |f: &Path| std::fs::metadata(f).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&files.key), mode(&old(&files.key))), (0o600, 0o600));
    }
    // Names given: those, not the old ones.
    let other = ["kasa".to_string()];
    let next = renew_by(db, FN, &other, None, None).await.unwrap();
    assert!(next.names.contains(&"kasa".into()) && !next.names.contains(&given[0]));
    // It also mends one that cannot be read.
    std::fs::write(&files.cert, "nothing").unwrap();
    renew_by(db, FN, &[], None, None).await.unwrap();
    assert!(files.load().is_ok());
}

/// The same callers with the same keys, over one channel or the other: allowed on a register the tax
/// service no longer holds, both ways.
#[tokio::test]
async fn a_deregistered_register_may_be_turned_to_https_and_back() {
    let (s, _) = stand().await;
    let db = s.db();
    sqlx::query("UPDATE node_state SET mode = 'DEREGISTERED' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(db)
        .await
        .unwrap();
    tls_on_by(db, FN, &[], None, None).await.unwrap();
    renew_by(db, FN, &[], None, None).await.unwrap();
    tls_off_by(db, FN, None, None).await.unwrap();
}

/// `prro <args>` beside the running gateway: the exit code and what it printed.
async fn prro(args: &[&str], config: &str) -> (i32, String) {
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(args)
        .args(["--config", config])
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
    let _serving = prro::runtime::singleton::acquire_serving(&s.cfg.database.db_path)
        .expect("the service's mark");
    let config = path.to_str().unwrap();
    let files = files(&s);
    let run = |args: Vec<&'static str>| async move {
        let all = [vec!["admin", "tls"], args].concat();
        prro(&all, config).await
    };
    let (code, said) = run(vec!["show", FN]).await;
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("HTTPS: off") && said.contains("certificate: none"));
    assert!(!files.folder.exists(), "looking makes nothing");

    let names = ["--name", "till.shop.example", "--name", "192.0.2.7"];
    let on = [vec!["on", FN], names.to_vec()].concat();
    let (code, said) = run(on).await;
    assert_eq!(code, 0, "{said}");
    let about = files.about().unwrap();
    for told in [
        "HTTPS: on",
        "https://127.0.0.1:18555",
        "made by the gateway",
        about.fingerprint.as_str(),
        "till.shop.example",
        "192.0.2.7",
        &about.valid_until.format("%Y-%m-%d").to_string(),
        "export-cert",
    ] {
        assert!(said.contains(told), "{told}: {said}");
    }

    let out = s.dir.path().join("for-the-till.pem");
    let out = out.to_str().unwrap();
    let export = ["admin", "tls", "export-cert", FN, "--out", out];
    let (code, said) = prro(&export, config).await;
    assert_eq!(code, 0, "{said}");
    assert!(said.contains(&about.fingerprint));
    public_only(&text(Path::new(out)), &secret_of(&files.key));
    assert_eq!(prro(&export, config).await.0, 73, "never written over");

    let own = Files::of(s.db(), "own");
    own.put(&make("own", &["kasa".to_string()], Utc::now()).unwrap())
        .unwrap();
    let (cert, key) = (own.cert.to_str().unwrap(), own.key.to_str().unwrap());
    let swapped = [
        "admin",
        "tls",
        "use-files",
        FN,
        "--cert",
        cert,
        "--key",
        files.key.to_str().unwrap(),
    ];
    let (code, said) = prro(&swapped, config).await;
    assert_eq!(code, 64, "{said}");
    assert!(said.contains("TLS_CERTIFICATE_REFUSED"), "{said}");
    let take = [
        "admin",
        "tls",
        "use-files",
        FN,
        "--cert",
        cert,
        "--key",
        key,
    ];
    let (code, said) = prro(&take, config).await;
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("names: kasa\n"), "{said}");

    let (code, said) = run(vec!["renew", FN, "--name", "kasa-2"]).await;
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("kasa-2"), "{said}");
    let (code, said) = run(vec!["off", FN]).await;
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("HTTPS: off") && said.contains("http://127.0.0.1:18555"));
    // Nothing of a key was printed, and nothing is on.
    assert!(!said.contains("PRIVATE"));
    assert!(!tls_state(&s.cfg, s.db(), FN).await.unwrap().on);
}

/// `prro doctor` has a line for a register that speaks HTTPS, and no other line when it is off.
#[tokio::test]
async fn doctor_says_until_when_the_certificate_is_valid() {
    let (s, _) = stand().await;
    let db = s.db();
    let lines = || async { prro::doctor::register_lines(&s.cfg, db).await.unwrap() };
    let off = lines().await;
    assert_eq!(off.len(), 1);
    let about = tls_on_by(db, FN, &[], None, None).await.unwrap();
    let line = |verdict: &str, about: &About, end: &str| {
        format!(
            "{verdict} register {FN}: speaks HTTPS, the certificate {} is valid until {}{end}",
            about.fingerprint,
            about.valid_until.format("%Y-%m-%d")
        )
    };
    let on = lines().await;
    assert_eq!(on, [off[0].clone(), line("[OK] ", &about, "")]);
    let files = files(&s);
    let ten_years = Duration::days(3652);
    for (left, end) in [
        (30, ": it ends soon"),
        (-3, ": it has ended, the calling programs refuse it"),
    ] {
        let from = Utc::now() - ten_years + Duration::days(left);
        files.put(&make(FN, &names(&[]), from).unwrap()).unwrap();
        let about = files.about().unwrap();
        assert_eq!(lines().await[1], line("[WARN]", &about, end));
    }
    std::fs::remove_file(&files.key).unwrap();
    let missing = &lines().await[1];
    assert!(
        missing.starts_with("[WARN]") && missing.contains("the listener is not served"),
        "{missing}"
    );
    tls_off_by(db, FN, None, None).await.unwrap();
    assert_eq!(lines().await, off);
}
