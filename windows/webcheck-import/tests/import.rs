//! The import against a fake gateway (`common::FakeGateway`): what is asked of the gateway for
//! each cashier, and the report the command prints — one line per cashier, the totals, the exit
//! code. The gateway's own checks (key there, opens, valid, whose, already registered) are the
//! gateway's tests (rust/prro/tests/add_operator_outcome.rs); here each of its outcomes is
//! relayed in the import's words.

mod common;

use common::*;
use prro_webcheck_import::gateway::{Answer, GatewayError, Outcome};

// ── the happy path ─────────────────────────────────────────────────────────────────────────

#[test]
fn two_cashiers_are_imported_with_the_keys_and_passwords_webcheck_holds() {
    let pc = Pc::new();
    pc.two_cashiers();
    let mut gateway = FakeGateway::default();

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    r.line(&format!("WebCheck register {WC} -> gateway register {FN}"));
    r.line(&format!(
        "  imported      {IVAN_NAME} (…7321): key file exists, opens, valid until 2049-12-31"
    ));
    r.line(&format!(
        "  imported      {PETRO_NAME} (…7654): key file exists, opens, valid until 2049-12-31"
    ));
    r.line("imported 2, already on the gateway 0, skipped 0, left out 0");
    // Each cashier handed to the gateway with WebCheck's password, undone; the key path as
    // WebCheck holds it; a test register (another number) asked to stay a test register.
    assert_eq!(gateway.calls.len(), 2);
    let (ivan, ivan_pw) = &gateway.calls[0];
    assert_eq!(
        (
            ivan.fiscal_number.as_str(),
            ivan.inn.as_str(),
            ivan.name.as_str()
        ),
        (FN, IVAN, IVAN_NAME)
    );
    assert_eq!(ivan.key_path, pc.key("ivan.jks").display().to_string());
    assert_eq!(ivan_pw, IVAN_PW.as_bytes());
    assert!(ivan.test_register_only && !ivan.dry_run);
    assert_eq!(gateway.calls[1].1, PETRO_PW.as_bytes());
    assert_no_secrets(
        &[("stdout", &r.out), ("stderr", &r.err)],
        &[IVAN_PW, PETRO_PW],
        &[IVAN, PETRO],
    );
}

#[test]
fn a_re_run_leaves_the_imported_cashiers_as_they_are() {
    let pc = Pc::new();
    pc.two_cashiers();
    let mut gateway = FakeGateway::answering(&[
        (IVAN, Outcome::AlreadySameKey),
        (PETRO, Outcome::AlreadySameKey),
    ]);

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    r.line(&format!(
        "  already       {IVAN_NAME} (…7321): on the gateway with this key — left as is"
    ));
    r.line(&format!(
        "  already       {PETRO_NAME} (…7654): on the gateway with this key — left as is"
    ));
    r.line("imported 0, already on the gateway 2, skipped 0, left out 0");
}

#[test]
fn a_cashier_on_the_gateway_with_another_key_is_left_as_is() {
    let pc = Pc::new();
    pc.two_cashiers();
    let mut gateway = FakeGateway::answering(&[(IVAN, Outcome::AlreadyOtherKey)]);

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    r.line(&format!(
        "  skipped       {IVAN_NAME} (…7321): on the gateway already, with another key — left \
         as is (renew-operator-key gives him a new one)"
    ));
    r.line("imported 1, already on the gateway 0, skipped 1, left out 0");
}

// ── skipped cashiers: the gateway's outcomes in the import's words ─────────────────────────

#[test]
fn a_missing_key_file_is_skipped_by_name_and_the_import_goes_on() {
    let pc = Pc::new();
    let absent = pc.key("ivan-is-not-here.jks");
    write_register(
        &pc.webcheck(),
        WC,
        &[
            Row::new(IVAN_NAME, &absent, IVAN_PW, IVAN),
            Row::new(PETRO_NAME, &pc.key("petro.jks"), PETRO_PW, PETRO),
        ],
    );
    let mut gateway = FakeGateway::answering(&[(IVAN, Outcome::KeyFileMissing)]);

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    r.line(&format!(
        "  skipped       {IVAN_NAME} (…7321): key file missing"
    ));
    r.line("imported 1, already on the gateway 0, skipped 1, left out 0");
    assert!(
        !r.out.contains("ivan-is-not-here") && !r.err.contains("ivan-is-not-here"),
        "no key path is printed"
    );
}

#[test]
fn a_row_without_a_key_path_is_skipped_without_asking_the_gateway() {
    let pc = Pc::new();
    let mut row = Row::new(IVAN_NAME, &pc.key("x"), IVAN_PW, IVAN);
    row.key_path = String::new();
    write_register(&pc.webcheck(), WC, &[row]);
    let mut gateway = FakeGateway::default();

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 65, "{}{}", r.out, r.err);
    r.line(&format!(
        "  skipped       {IVAN_NAME} (…7321): key file missing"
    ));
    assert!(gateway.calls.is_empty());
}

#[test]
fn a_key_that_does_not_open_with_webchecks_password_is_skipped() {
    let pc = Pc::new();
    pc.two_cashiers();
    let mut gateway = FakeGateway::answering(&[(IVAN, Outcome::KeyDoesNotOpen)]);

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    r.line(&format!(
        "  skipped       {IVAN_NAME} (…7321): key file exists, but the key does not open \
         with the password WebCheck holds"
    ));
}

#[test]
fn an_expired_key_is_skipped_with_its_end_date() {
    let pc = Pc::new();
    pc.two_cashiers();
    let mut gateway = FakeGateway::answering(&[(
        IVAN,
        Outcome::CertificateExpired {
            valid_to: Some("2023-11-14".into()),
        },
    )]);

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    r.line(&format!(
        "  skipped       {IVAN_NAME} (…7321): key file exists and opens, but its certificate \
         expired on 2023-11-14"
    ));
}

/// The check itself is the gateway's (`cashier_keys::key_holder_is_cashier`, tested in
/// rust/prro/tests/operator_key_holder.rs and add_operator_outcome.rs); the tool relays the
/// gateway's KEY_OF_ANOTHER_PERSON as the import has always worded it.
#[test]
fn a_key_whose_certificate_names_another_person_is_skipped() {
    let pc = Pc::new();
    pc.two_cashiers();
    let mut gateway = FakeGateway::answering(&[(
        IVAN,
        Outcome::KeyOfAnotherPerson {
            holder_last4: "7666".into(),
        },
    )]);

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    r.line(&format!(
        "  skipped       {IVAN_NAME} (…7321): the key's certificate is issued to another \
         person (tax number …7666), not to this cashier"
    ));
    r.line(&format!(
        "  imported      {PETRO_NAME} (…7654): key file exists, opens, valid until 2049-12-31"
    ));
}

#[test]
fn a_key_whose_certificate_the_ca_does_not_give_is_skipped() {
    let pc = Pc::new();
    write_register(
        &pc.webcheck(),
        WC,
        &[Row::new(OLENA_NAME, &pc.key("olena.pfx"), OLENA_PW, OLENA)],
    );
    let mut gateway = FakeGateway::answering(&[(OLENA, Outcome::NoCertificate)]);

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 65, "{}{}", r.out, r.err);
    r.line(&format!(
        "  skipped       {OLENA_NAME} (…1828): key file exists and opens, but it carries no \
         certificate and the certificate could not be fetched from the CA"
    ));
}

#[test]
fn the_gateways_failures_are_skipped_with_what_to_do() {
    let pc = Pc::new();
    pc.two_cashiers();
    let mut gateway =
        FakeGateway::answering(&[(IVAN, Outcome::Failed), (PETRO, Outcome::InvalidInput)]);

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 65, "{}{}", r.out, r.err);
    r.line(&format!(
        "  skipped       {IVAN_NAME} (…7321): not registered: the gateway could not register \
         him (FAILED) — run its add-operator for him by hand to see why"
    ));
    r.line(&format!(
        "  skipped       {PETRO_NAME} (…7654): not registered: the gateway refused what \
         WebCheck holds for him as input (INVALID_INPUT)"
    ));
}

#[test]
fn rows_without_a_tax_number_a_name_or_a_password_are_skipped() {
    let pc = Pc::new();
    let mut empty = Row::new(OLENA_NAME, &pc.key("olena.jks"), OLENA_PW, OLENA);
    empty.keypass = String::new();
    let mut unreadable = Row::new("Сидоренко Сидір", &pc.key("s.jks"), "x", "2222233333");
    unreadable.keypass = obfuscate(&[b'a', 0x98], "3333");
    write_register(
        &pc.webcheck(),
        WC,
        &[
            Row::new(IVAN_NAME, &pc.key("ivan.jks"), IVAN_PW, ""),
            Row::new("", &pc.key("petro.jks"), PETRO_PW, PETRO),
            empty,
            unreadable,
        ],
    );
    let mut gateway = FakeGateway::default();

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 65, "{}{}", r.out, r.err);
    r.line(&format!(
        "  skipped       {IVAN_NAME} (…): WebCheck holds no tax number for this cashier"
    ));
    r.line("  skipped        (…7654): WebCheck holds no name for this cashier");
    r.line(&format!(
        "  skipped       {OLENA_NAME} (…1828): WebCheck holds an EMPTY key password for this \
         cashier"
    ));
    r.line(
        "  skipped       Сидоренко Сидір (…3333): WebCheck holds the key password for this \
         cashier in a form that could not be read",
    );
    // The trap of 2026-12-15: a TEST-mode register works in <fn>_TS.db.
    r.line(&format!(
        "  note          an EMPTY password in DB\\{WC}.db: a register in TEST mode in WebCheck \
         keeps its working data in DB\\{WC}_TS.db, not in DB\\{WC}.db — this tool reads only \
         DB\\{WC}.db"
    ));
    assert!(
        gateway.calls.is_empty(),
        "the gateway is not asked for them"
    );
}

#[test]
fn an_unreadable_password_alone_gives_no_test_mode_note() {
    let pc = Pc::new();
    let mut unreadable = Row::new(IVAN_NAME, &pc.key("ivan.jks"), "x", IVAN);
    unreadable.keypass = obfuscate(&[b'a', 0x98], "3333");
    write_register(&pc.webcheck(), WC, &[unreadable]);

    let r = run_with(&pc.request(WC), &mut FakeGateway::default());

    assert!(!r.out.contains("note"), "{}", r.out);
}

#[test]
fn nobody_imported_is_a_failure_with_exit_code_65() {
    let pc = Pc::new();
    pc.two_cashiers();
    let mut gateway = FakeGateway::answering(&[
        (
            IVAN,
            Outcome::CertificateExpired {
                valid_to: Some("2023-11-14".into()),
            },
        ),
        (PETRO, Outcome::KeyFileMissing),
    ]);

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 65, "{}{}", r.out, r.err);
    assert!(r.err.contains("nobody could be imported"), "{}", r.err);
    r.line("imported 0, already on the gateway 0, skipped 2, left out 0");
}

// ── WebCheck's deferred keys ───────────────────────────────────────────────────────────────

#[test]
fn a_deferred_key_row_is_never_imported_neither_as_a_cashier_nor_as_his_key() {
    let pc = Pc::new();
    write_register(
        &pc.webcheck(),
        WC,
        &[
            Row::new(IVAN_NAME, &pc.key("ivan.jks"), IVAN_PW, IVAN),
            Row::new(
                "Відкладений ключ",
                &pc.key("ivan-renewed.jks"),
                "Renewed-Key-Pass-77",
                &format!("R{IVAN}"),
            ),
            Row::new(
                "Відкладений ключ",
                &pc.key("orphan.jks"),
                "Orphan-Key-Pass-55",
                &format!("R{PETRO}"),
            ),
        ],
    );
    let mut gateway = FakeGateway::default();

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    r.line(&format!(
        "  imported      {IVAN_NAME} (…7321): key file exists, opens, valid until 2049-12-31"
    ));
    for l4 in ["7321", "7654"] {
        r.line(&format!(
            "  deferred key  (…{l4}): WebCheck holds a deferred (renewed) key of this \
             cashier — not imported: WebCheck itself switches to it when his current key is \
             about to end; when it has, give it to the gateway with renew-operator-key"
        ));
    }
    assert!(!r.out.contains("Відкладений"), "{}", r.out);
    r.line("imported 1, already on the gateway 0, skipped 0, left out 0");
    // Only his CURRENT key went to the gateway, once.
    assert_eq!(gateway.asked(), vec![IVAN]);
    assert_eq!(
        gateway.calls[0].0.key_path,
        pc.key("ivan.jks").display().to_string()
    );
    assert_eq!(gateway.calls[0].1, IVAN_PW.as_bytes());
}

// ── --only-inn ─────────────────────────────────────────────────────────────────────────────

#[test]
fn only_inn_picks_one_cashier_of_two() {
    let pc = Pc::new();
    pc.two_cashiers();
    let mut req = pc.request(WC);
    req.only_inn = vec![PETRO.into(), "1999000111".into()];
    let mut gateway = FakeGateway::default();

    let r = run_with(&req, &mut gateway);

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    r.line(&format!(
        "  left out      {IVAN_NAME} (…7321): not named by --only-inn"
    ));
    r.line(&format!(
        "  imported      {PETRO_NAME} (…7654): key file exists, opens, valid until 2049-12-31"
    ));
    r.line("  not found     (…0111): --only-inn names no cashier of this WebCheck register");
    assert!(!r.out.contains("(…7654): --only-inn names"), "{}", r.out);
    r.line("imported 1, already on the gateway 0, skipped 0, left out 1");
    assert_eq!(gateway.asked(), vec![PETRO]);
}

#[test]
fn only_inn_leaves_out_the_deferred_keys_of_cashiers_it_does_not_name() {
    let pc = Pc::new();
    write_register(
        &pc.webcheck(),
        WC,
        &[
            Row::new(IVAN_NAME, &pc.key("ivan.jks"), IVAN_PW, IVAN),
            Row::new(PETRO_NAME, &pc.key("petro.jks"), PETRO_PW, PETRO),
            Row::new(
                "Відкладений ключ",
                &pc.key("ivan.jks"),
                IVAN_PW,
                &format!("R{IVAN}"),
            ),
        ],
    );
    let mut req = pc.request(WC);
    req.only_inn = vec![PETRO.into()];

    let r = run_with(&req, &mut FakeGateway::default());

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(!r.out.contains("deferred key"), "{}", r.out);
}

// ── the dry run ────────────────────────────────────────────────────────────────────────────

#[test]
fn a_dry_run_asks_the_gateway_to_check_only_and_says_what_would_be_done() {
    let pc = Pc::new();
    write_register(
        &pc.webcheck(),
        WC,
        &[
            Row::new(IVAN_NAME, &pc.key("ivan.jks"), IVAN_PW, IVAN),
            Row::new(PETRO_NAME, &pc.key("petro.jks"), PETRO_PW, PETRO),
            Row::new(OLENA_NAME, &pc.key("olena.pfx"), OLENA_PW, OLENA),
        ],
    );
    let mut gateway = FakeGateway::answering(&[
        (
            IVAN,
            Outcome::WouldRegister {
                valid_to: Some("2049-12-31".into()),
                certificate_from_ca: false,
            },
        ),
        (
            PETRO,
            Outcome::CertificateExpired {
                valid_to: Some("2023-11-14".into()),
            },
        ),
        (
            OLENA,
            Outcome::WouldRegister {
                valid_to: None,
                certificate_from_ca: true,
            },
        ),
    ]);
    let mut req = pc.request(WC);
    req.dry_run = true;

    let r = run_with(&req, &mut gateway);

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(gateway.calls.iter().all(|(reg, _)| reg.dry_run));
    r.line(&format!(
        "WebCheck register {WC} -> gateway register {FN} (dry run: nothing is written)"
    ));
    r.line(&format!(
        "  would import  {IVAN_NAME} (…7321): key file exists, opens, valid until 2049-12-31"
    ));
    r.line(&format!(
        "  skipped       {PETRO_NAME} (…7654): key file exists and opens, but its \
         certificate expired on 2023-11-14"
    ));
    r.line(&format!(
        "  would import  {OLENA_NAME} (…1828): key file exists and opens; it carries no \
         certificate — the import fetches it from the CA and checks it then"
    ));
    r.line("would import 2, already on the gateway 0, skipped 1, left out 0");
}

#[test]
fn a_dry_run_names_who_is_already_on_the_gateway() {
    let pc = Pc::new();
    pc.two_cashiers();
    let mut gateway = FakeGateway::answering(&[
        (IVAN, Outcome::AlreadySameKey),
        (PETRO, Outcome::AlreadyRegistered),
    ]);
    let mut req = pc.request(WC);
    req.dry_run = true;

    let r = run_with(&req, &mut gateway);

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    r.line(&format!(
        "  already       {PETRO_NAME} (…7654): on the gateway already; his key file carries no \
         certificate, so whether it is the key he has there is checked by the real run"
    ));
    r.line("would import 0, already on the gateway 2, skipped 0, left out 0");
}

// ── the register: refused by the gateway at its first answer ───────────────────────────────

#[test]
fn a_register_not_on_the_gateway_is_refused() {
    let pc = Pc::new();
    pc.two_cashiers();
    let mut gateway = FakeGateway::answering(&[(IVAN, Outcome::RegisterUnknown)]);

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 64, "{}{}", r.out, r.err);
    assert!(
        r.err.contains(&format!(
            "prro-webcheck-import: register {FN} is not on this gateway — add it with `prro \
             admin add-fn` first (nothing was written)"
        )),
        "{}",
        r.err
    );
    assert!(r.out.is_empty(), "{}", r.out);
    assert_eq!(gateway.asked(), vec![IVAN], "nothing more is asked");
}

#[test]
fn a_production_register_takes_the_cashiers_of_the_same_register_only() {
    let pc = Pc::new();
    pc.two_cashiers();
    let mut gateway = FakeGateway::answering(&[(IVAN, Outcome::RegisterNotTest)]);

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 64, "{}{}", r.out, r.err);
    assert!(gateway.calls[0].0.test_register_only);
    assert!(
        r.err.contains(&format!(
            "register {FN} is a production register: its cashiers are imported only from the \
             same register in WebCheck (--webcheck-fn {FN}), not from register {WC}"
        )),
        "{}",
        r.err
    );
    assert!(r.out.is_empty(), "{}", r.out);
    assert_eq!(gateway.asked(), vec![IVAN]);
}

#[test]
fn a_production_register_imports_from_its_own_register_in_webcheck() {
    let pc = Pc::new();
    write_register(
        &pc.webcheck(),
        FN,
        &[Row::new(IVAN_NAME, &pc.key("ivan.jks"), IVAN_PW, IVAN)],
    );
    let mut gateway = FakeGateway::default();

    let r = run_with(&pc.request(FN), &mut gateway);

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(
        !gateway.calls[0].0.test_register_only,
        "the same register: any mode"
    );
    r.line("imported 1, already on the gateway 0, skipped 0, left out 0");
}

#[test]
fn a_gateway_that_cannot_be_asked_stops_the_import() {
    let pc = Pc::new();
    pc.two_cashiers();
    let mut gateway = FakeGateway::default();
    gateway.answers.insert(
        IVAN.into(),
        Err(GatewayError::NoOutcome { exit_code: Some(2) }),
    );

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 69, "{}{}", r.out, r.err);
    assert!(
        r.err.contains("without an outcome line (exit code 2)"),
        "{}",
        r.err
    );
    assert_eq!(gateway.asked(), vec![IVAN]);
}

#[test]
fn a_stop_after_a_registration_still_prints_what_was_done() {
    let pc = Pc::new();
    pc.two_cashiers();
    let mut gateway = FakeGateway::default();
    gateway.answers.insert(
        PETRO.into(),
        Err(GatewayError::NotStarted("not found".into())),
    );

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 69, "{}{}", r.out, r.err);
    r.line(&format!(
        "  imported      {IVAN_NAME} (…7321): key file exists, opens, valid until 2049-12-31"
    ));
    assert!(
        r.err.contains("the gateway program did not start"),
        "{}",
        r.err
    );
}

// ── where it runs ──────────────────────────────────────────────────────────────────────────

#[test]
fn beside_a_running_gateway_the_import_runs_and_says_so() {
    let pc = Pc::new();
    pc.two_cashiers();
    let mut gateway = FakeGateway::default();
    for inn in [IVAN, PETRO] {
        gateway.answers.insert(
            inn.into(),
            Ok(Answer {
                outcome: registered(),
                service_running: true,
            }),
        );
    }

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert_eq!(
        r.err.matches("the gateway is running").count(),
        1,
        "{}",
        r.err
    );
    r.line("imported 2, already on the gateway 0, skipped 0, left out 0");
}

#[test]
fn with_the_gateway_stopped_the_import_says_nothing_about_a_running_one() {
    let pc = Pc::new();
    pc.two_cashiers();

    let r = run_with(&pc.request(WC), &mut FakeGateway::default());

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(!r.err.contains("the gateway is running"), "{}", r.err);
}
