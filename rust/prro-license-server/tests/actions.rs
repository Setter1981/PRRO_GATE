//! Every action of a person, through the command and through the page; the pages that show it.

mod common;

use axum::http::StatusCode;
use chrono::Duration;
use common::*;
use prro_license_contract::*;
use prro_license_server::store::{terms, Term};
use prro_license_server::term::replay;

async fn log(h: &H, fiscal_number: &str) -> Vec<Term> {
    let mut conn = h.st.pool.acquire().await.unwrap();
    let log = terms(&mut conn, fiscal_number).await.unwrap();
    let rows: Vec<_> = log.iter().map(|t| t.row.clone()).collect();
    let paid = h.paid_until(fiscal_number).await;
    assert_eq!(
        replay(&rows).map(|d| d.map(|d| d.to_string())),
        Ok(paid),
        "the replay of the log"
    );
    log
}

fn of(f: &str) -> String {
    format!("/register/{f}")
}

/// The terms: months, a date, a benefit — a command on one register, the page on another; the
/// same log, and the audit says who.
#[tokio::test]
async fn terms_by_the_command_and_by_the_page() {
    let h = harness().await;
    h.check(&[reg(REG), reg(REG2)]).await;
    h.clock.set(t("2027-03-31T08:00:00Z"));

    h.cli(&["extend", "--register", REG, "--note", "рахунок 7"])
        .await
        .unwrap();
    h.cli(&["extend", "--register", REG, "--months=2", "--basis=manual"])
        .await
        .unwrap();
    h.cli(&["benefit", "--register", REG, "--months", "3"])
        .await
        .unwrap();
    h.cli(&["benefit", "--register", REG, "--until", "2027-12-01"])
        .await
        .unwrap();
    h.cli(&[
        "set-until",
        "--register",
        REG,
        "--until=2027-06-15",
        "--basis=other_product",
        "--note=інша програма, чек від 01.01",
    ])
    .await
    .unwrap();

    h.done(
        &of(REG2),
        "action=extend&months=1&basis=paid&note=%D1%80%D0%B0%D1%85%D1%83%D0%BD%D0%BE%D0%BA+7",
    )
    .await;
    h.done(&of(REG2), "action=extend&months=2&basis=manual")
        .await;
    h.done(&of(REG2), "action=benefit&months=3&until=").await;
    h.done(&of(REG2), "action=benefit&months=&until=2027-12-01")
        .await;
    h.done(
        &of(REG2),
        "action=until&until=2027-06-15&basis=other_product&note=x",
    )
    .await;

    let want = [
        (Some(1), "2027-04-30", "paid"),
        (Some(2), "2027-06-30", "manual"),
        (Some(3), "2027-09-30", "benefit"),
        (None, "2027-12-01", "benefit"),
        (None, "2027-06-15", "other_product"),
    ];
    for (f, who) in [(REG, "cli"), (REG2, "page")] {
        let log = log(&h, f).await;
        let got: Vec<_> = log
            .iter()
            .map(|t| (t.row.months, t.row.to.to_string(), t.basis.clone()))
            .collect();
        let want = want.map(|(m, d, b)| (m, d.to_string(), b.to_string()));
        assert_eq!(got, want, "{f}");
        assert!(log.iter().all(|t| t.who == who));
        assert_eq!(log[0].note, "рахунок 7");
        let audited = h.audit().await;
        let mine = (who.to_string(), "term".to_string(), f.to_string());
        assert_eq!(audited.iter().filter(|a| **a == mine).count(), 5);
    }
    let page = h.page(&of(REG2)).await;
    for shown in [
        "30.04.2027",
        "сплачено за інший продукт",
        "рахунок 7",
        "15.06.2027",
    ] {
        assert!(page.contains(shown), "{shown}");
    }
    assert!(!page.contains("не збігається"));
}

/// L3 through an action: on the last paid day, a day after it, and from the end of January.
#[tokio::test]
async fn l3_a_renewal_counts_from_the_paid_date_or_from_today() {
    let h = harness().await;
    h.clock.set(t("2027-01-31T08:00:00Z"));
    h.ask(reg(REG)).await;
    for (now, want) in [
        ("2027-01-31T08:00:00Z", "2027-02-28"),
        // The last paid day, a minute before its end in Kyiv.
        ("2027-02-28T21:59:00Z", "2027-03-28"),
        // The next day has begun in Kyiv (not in UTC).
        ("2027-03-28T21:00:00Z", "2027-04-29"),
    ] {
        h.clock.set(t(now));
        h.cli(&["extend", "--register", REG]).await.unwrap();
        assert_eq!(h.paid_until(REG).await.as_deref(), Some(want), "{now}");
    }
    log(&h, REG).await;
}

/// What is refused is refused by both doors, and writes nothing.
#[tokio::test]
async fn refused_actions_write_nothing() {
    let h = harness().await;
    let mut test = reg("4000000009");
    test.production = false;
    h.check(&[reg(REG), test]).await;
    h.cli(&["extend", "--register", REG, "--months", "12"])
        .await
        .unwrap();
    let before = h.audit().await.len();
    // The command and what it says; the page, its form and what it says.
    for (command, said, page, form, words) in [
        (
            "extend --register 4999999999",
            "no such register",
            "/register/4999999999",
            "action=extend&months=1&basis=paid",
            "такої каси немає",
        ),
        (
            "extend --register 4000000009",
            "a test register",
            "/register/4000000009",
            "action=extend&months=1&basis=paid",
            "тестовій касі",
        ),
        (
            "extend --register 4000000001 --months 0",
            "the number of months",
            "/register/4000000001",
            "action=extend&months=0&basis=paid",
            "кількість місяців",
        ),
        (
            "extend --register 4000000001 --months 37",
            "the number of months",
            "/register/4000000001",
            "action=extend&months=37&basis=paid",
            "кількість місяців",
        ),
        (
            "set-until --register 4000000001 --until 2027-06-15 --basis other_product",
            "needs a note",
            "/register/4000000001",
            "action=until&until=2027-06-15&basis=other_product&note=+",
            "потрібна примітка",
        ),
        (
            "set-until --register 4000000001 --until 2207-06-15 --basis paid",
            "not a date",
            "/register/4000000001",
            "action=until&until=2207-06-15&basis=paid",
            "дата",
        ),
        (
            "set-until --register 4000000001 --until 15.06.2027 --basis paid",
            "not a date",
            "/register/4000000001",
            "action=until&until=15.06.2027&basis=paid",
            "дата",
        ),
        (
            "benefit --register 4000000001 --until 2027-06-15",
            "would end before",
            "/register/4000000001",
            "action=benefit&months=&until=2027-06-15",
            "раніше за чинний строк",
        ),
        (
            "benefit --register 4000000001 --until 2029-06-15 --months 1",
            "cannot be used with",
            "/register/4000000001",
            "action=benefit&months=1&until=2029-06-15",
            "Не зроблено",
        ),
        (
            "trial-again --register 4000000001",
            "a term is in force",
            "/register/4000000001",
            "action=trial",
            "строк діє",
        ),
        (
            "dealer confirm --register 4000000001 --dealer 20000001",
            "no check has named",
            "/register/4000000001",
            "action=dealer_confirm&dealer=20000001",
            "не назвала",
        ),
        (
            "dealer add --edrpou 123 --name x",
            "an EDRPOU is 8 digits",
            "/dealers",
            "action=add&edrpou=123&name=x",
            "8 цифр",
        ),
        (
            "dealer add --edrpou 10000000 --name x",
            "there is a dealer",
            "/dealers",
            "action=add&edrpou=10000000&name=x",
            "вже є",
        ),
        (
            "dealer add --edrpou 20000001 --name=",
            "the name is empty",
            "/dealers",
            "action=add&edrpou=20000001&name=+",
            "назва порожня",
        ),
        (
            "dealer suspend --edrpou 10000000",
            "dealer 0 is us",
            "/dealers",
            "action=suspend&edrpou=10000000",
            "це ми",
        ),
        (
            "dealer rename --edrpou 20000001 --name x",
            "no such dealer",
            "/dealers",
            "action=rename&edrpou=20000001&name=x",
            "такого дилера немає",
        ),
        (
            "set-tax-number 4999999999 87654321 --note x",
            "no such register",
            "/register/4999999999",
            "action=tax_number&tax_number=87654321&note=x",
            "такої каси немає",
        ),
        (
            "set-tax-number 4000000009 87654321 --note x",
            "a test register",
            "/register/4000000009",
            "action=tax_number&tax_number=87654321&note=x",
            "тестовій касі",
        ),
        (
            "set-tax-number 4000000001 8765/4321 --note x",
            "a tax number is",
            "/register/4000000001",
            "action=tax_number&tax_number=8765%2F4321&note=x",
            "від 1 до 20 літер",
        ),
    ] {
        let args: Vec<&str> = command.split_whitespace().collect();
        let e = h.cli(&args).await.unwrap_err().to_string();
        assert!(e.contains(said), "{command}: {e}");
        let r = h.act(page, form).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{form}");
        assert!(r.body.contains(words), "{form}: {}", r.body);
    }
    assert!(h
        .cli(&["name-client", "--tax-number", "555", "--name", "x"])
        .await
        .is_err());
    assert_eq!(
        h.act("/dealers", "action=burn&edrpou=20000001")
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(h.audit().await.len(), before);
    assert_eq!(h.paid_until(REG).await.as_deref(), Some("2028-03-10"));
}

#[tokio::test]
async fn a_trial_again_by_the_command_and_by_the_page() {
    let h = harness().await;
    h.check(&[reg(REG), reg(REG2)]).await;
    h.clock.advance(Duration::days(20));
    h.cli(&["trial-again", "--register", REG, "--note", "просили"])
        .await
        .unwrap();
    h.done(&of(REG2), "action=trial&note=x").await;
    let a = h.check(&[reg(REG), reg(REG2)]).await;
    for r in &a.registers {
        assert_eq!(h.licence(r).kind, LicenceKind::Trial);
    }
    assert!(h.page(&of(REG)).await.contains("просили"));
}

/// Somebody was first with a false tax number: the owner's check is told, the register is on
/// «Увага», and a person puts it right — in the trial and again in a term.
#[tokio::test]
async fn a_person_corrects_whose_a_register_is() {
    use prro_license_server::attention::attention;
    let h = harness().await;
    let named = |f: &str, tax: &str| CheckRegister {
        tax_number: tax.into(),
        ..reg(f)
    };
    let disputed = || async {
        let a = attention(&h.st).await.unwrap();
        let list = a.owner_disputed.into_iter();
        list.map(|r| r.fiscal_number).collect::<Vec<_>>()
    };
    let both = |tax: &str| [named(REG, tax), named(REG2, tax)];
    h.check(&both("99999999")).await;
    assert!(disputed().await.is_empty());
    for paid in [false, true] {
        // In the term it is the other way round: the register moved to another owner.
        let (was, owner) = if paid {
            (TAX, "87654321")
        } else {
            ("99999999", TAX)
        };
        if paid {
            for f in [REG, REG2] {
                h.cli(&["extend", "--register", f, "--months", "12"])
                    .await
                    .unwrap();
            }
        }
        let before = h.check(&both(owner)).await.registers;
        for r in &before {
            assert_eq!(h.licence(r).tax_number, was);
            assert!(r.notice.is_some());
        }
        assert_eq!(disputed().await, [REG, REG2]);
        let page = h.page("/attention").await;
        assert!(page.contains("інший податковий номер") && page.contains(owner));
        h.cli(&["set-tax-number", REG, owner, "--note", "довідка 5"])
            .await
            .unwrap();
        h.done(
            &of(REG2),
            &format!("action=tax_number&tax_number={owner}&note=x"),
        )
        .await;
        assert!(disputed().await.is_empty());
        for (r, old) in h.check(&both(owner)).await.registers.iter().zip(&before) {
            let l = h.licence(r);
            assert_eq!((l.tax_number.as_str(), &r.notice), (owner, &None));
            assert_eq!(l.valid_to, h.licence(old).valid_to, "the same time");
        }
    }
    let audited: Vec<(String, String, String)> =
        sqlx::query_as("SELECT who, subject, detail FROM audit WHERE action = 'tax_number'")
            .fetch_all(&h.st.pool)
            .await
            .unwrap();
    assert_eq!(audited.len(), 4);
    let row = |who: &str, f: &str, d: &str| (who.to_string(), f.to_string(), d.to_string());
    assert_eq!(
        audited[0],
        row("cli", REG, "99999999 -> 12345678; довідка 5")
    );
    assert_eq!(audited[3], row("page", REG2, "12345678 -> 87654321; x"));
}

/// The page offers the number a stranger's check named: without a note it is not one click.
#[tokio::test]
async fn a_register_changes_its_owner_only_with_a_note() {
    let h = harness().await;
    h.ask(reg(REG)).await;
    let other = "99999999";
    h.ask(CheckRegister {
        tax_number: other.into(),
        ..reg(REG)
    })
    .await;
    let before = h.audit().await;
    for note in ["", " "] {
        let e = h.cli(&["set-tax-number", REG, other, "--note", note]).await;
        let e = e.map_or_else(|e| e.to_string(), |_| "done".into());
        assert!(e.contains("needs a note"), "assertion failed: {e}");
        let form = format!("action=tax_number&tax_number={other}&note={note}");
        let r = h.act(&of(REG), &form.replace(' ', "+")).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert!(r.body.contains("потрібна примітка"), "{}", r.body);
    }
    assert_eq!(h.audit().await, before);
    assert_eq!(h.count("SELECT COUNT(*) FROM clients").await, 1);
    let owned = format!("SELECT COUNT(*) FROM registers WHERE tax_number = '{other}'");
    assert_eq!(h.count(&owned).await, 0);
    h.cli(&["set-tax-number", REG, other, "--note", "лист"])
        .await
        .unwrap();
    assert_eq!(h.count(&owned).await, 1);
}

#[tokio::test]
async fn dealers_by_the_command_and_by_the_page() {
    let h = harness().await;
    let named = |f: &str, d: &str| CheckRegister {
        dealer_named: Some(d.into()),
        ..reg(f)
    };
    let (a, b) = ("20000001", "2000000002");
    h.cli(&["dealer", "add", "--edrpou", a, "--name", "Дилер А"])
        .await
        .unwrap();
    h.done("/dealers", &format!("action=add&edrpou={b}&name=Dealer+B"))
        .await;
    h.check(&[named(REG, a), named(REG2, a)]).await;
    h.cli(&["dealer", "confirm", "--register", REG, "--dealer", a])
        .await
        .unwrap();
    h.done(&of(REG2), &format!("action=dealer_confirm&dealer={a}"))
        .await;
    h.check(&[named(REG, b), named(REG2, b)]).await;
    h.cli(&["dealer", "suspend", "--edrpou", b]).await.unwrap();
    assert!(
        h.cli(&["dealer", "confirm", "--register", REG, "--dealer", b])
            .await
            .is_err(),
        "suspended"
    );
    h.done("/dealers", &format!("action=resume&edrpou={b}"))
        .await;
    h.cli(&["dealer", "refuse", "--register", REG, "--dealer", b])
        .await
        .unwrap();
    h.done(&of(REG2), &format!("action=dealer_confirm&dealer={b}"))
        .await;
    h.done("/dealers", &format!("action=rename&edrpou={b}&name=New+B"))
        .await;
    h.done("/dealers", &format!("action=suspend&edrpou={b}"))
        .await;
    h.cli(&["dealer", "resume", "--edrpou", b]).await.unwrap();
    h.cli(&["dealer", "rename", "--edrpou", a, "--name", "Новий А"])
        .await
        .unwrap();
    let answers = h.check(&[named(REG, b), named(REG2, b)]).await.registers;
    let dealers: Vec<_> = answers.iter().map(|r| h.licence(r).dealer).collect();
    assert_eq!(dealers, [a, b]);
    let actions: Vec<(String, String)> = h
        .audit()
        .await
        .into_iter()
        .filter(|(who, ..)| who != "test")
        .map(|(who, action, _)| (who, action))
        .collect();
    let want = [
        ("cli", "dealer_add"),
        ("page", "dealer_add"),
        ("cli", "dealer_confirm"),
        ("page", "dealer_confirm"),
        ("cli", "dealer_suspend"),
        ("page", "dealer_resume"),
        ("cli", "dealer_change_refuse"),
        ("page", "dealer_change_approve"),
        ("page", "dealer_rename"),
        ("page", "dealer_suspend"),
        ("cli", "dealer_resume"),
        ("cli", "dealer_rename"),
    ]
    .map(|(w, a)| (w.to_string(), a.to_string()));
    assert_eq!(actions, want);
    let page = h.page("/dealers").await;
    assert!(page.contains("Новий А") && page.contains("New B") && page.contains("Ми"));
    assert!(h.page("/journal").await.contains("dealer_change_approve"));
}

#[tokio::test]
async fn a_client_is_named_and_found() {
    let h = harness().await;
    h.check(&[
        reg(REG),
        CheckRegister {
            tax_number: "87654321".into(),
            ..reg(REG2)
        },
    ])
    .await;
    h.cli(&[
        "name-client",
        "--tax-number",
        TAX,
        "--name",
        "Крамниця «Приклад»",
    ])
    .await
    .unwrap();
    h.done(&of(REG2), "action=client_name&name=Second+shop")
        .await;
    for (q, found, not) in [
        // «приклад», in another case.
        ("%D0%BF%D1%80%D0%B8%D0%BA%D0%BB%D0%B0%D0%B4", REG, REG2),
        ("second", REG2, REG),
        ("87654", REG2, REG),
        ("0000001", REG, REG2),
    ] {
        let page = h.page(&format!("/?q={q}")).await;
        assert!(page.contains(&of(found)), "{q}");
        assert!(!page.contains(&of(not)), "{q}");
    }
}

/// The whole road of the keys, as the steps are typed: `key new` on the server, `delegation make`
/// with a (throwaway) root key's file on the owner's machine, `delegation install`.
#[tokio::test]
async fn the_keys_road_by_the_commands() {
    let h = harness_without_delegation("").await;
    let file = |name: &str| h.dir.path().join(name).display().to_string();
    assert!(
        h.cli(&["key", "new"]).await.is_err(),
        "never over an existing key"
    );
    std::fs::rename(file("issuing.key"), file("old.key")).unwrap();
    let printed = h.cli(&["key", "new"]).await.unwrap();
    let public = printed.lines().next().unwrap().to_string();
    assert_eq!(public.len(), 64);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(file("issuing.key"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    std::fs::write(file("root.key"), &h.root_pkcs8).unwrap();
    let make = |days: &str, out: &str, root: &str| {
        vec![
            "delegation".to_string(),
            "make".to_string(),
            format!("--root-key={}", file(root)),
            format!("--issuing-key={public}"),
            format!("--days={days}"),
            format!("--out={}", file(out)),
        ]
    };
    let run = |args: Vec<String>| {
        let h = &h;
        async move {
            h.cli_raw(&args.iter().map(String::as_str).collect::<Vec<_>>())
                .await
        }
    };
    let said = run(make("365", "d.json", "root.key")).await.unwrap();
    assert!(said.contains(&public) && !said.contains("NOTE"), "{said}");
    assert!(
        run(make("365", "d.json", "root.key")).await.is_err(),
        "never over an existing file"
    );
    assert!(run(make("0", "zero.json", "root.key")).await.is_err());
    // A root this program does not know: written, and said.
    let said = run(make("365", "foreign.json", "old.key")).await.unwrap();
    assert!(said.contains("NOTE"), "{said}");
    let refused = h
        .cli(&["delegation", "install", "--file", &file("foreign.json")])
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("not signed"), "{refused}");
    h.cli(&["delegation", "install", "--file", &file("d.json")])
        .await
        .unwrap();
    // The running server still holds the old key: nothing is issued until it is restarted.
    assert_eq!(h.ask(reg(REG)).await.licence, None);
    let restarted =
        prro_license_server::state::open(h.st.cfg.clone(), h.clock.clone(), h.st.roots.clone())
            .await
            .unwrap();
    let a = prro_license_server::check::check(&restarted, &h.request(&[reg(REG)]), None)
        .await
        .unwrap();
    h.licence(&a.registers[0]);
    let actions: Vec<_> = h.audit().await.into_iter().map(|a| a.1).collect();
    assert_eq!(actions, ["key_new", "delegation_install"]);
}

#[tokio::test]
async fn a_delegation_by_the_page_and_the_ones_that_are_refused() {
    use prro_license_server::keys::{make_delegation, make_key_file};
    let h = harness_without_delegation("").await;
    let own = h.st.key.as_ref().unwrap().public_hex().to_string();
    let other = make_key_file(&h.dir.path().join("other.key")).unwrap();
    let text = |key: &str, at, days| {
        let d = make_delegation(&h.root_pkcs8, key, at, days).unwrap();
        serde_json::to_string(&d).unwrap()
    };
    let form = |text: &str| {
        let hex: String = text.bytes().map(|b| format!("%{b:02X}")).collect();
        format!("delegation={hex}")
    };
    let now = h.now();
    let good = text(&own, now, 365);
    for (body, words) in [
        ("{}".to_string(), "не файл доручення"),
        (good.replace("licence", "release"), "не справжнє"),
        (text(&other, now, 365), "іншого ключа"),
        (text(&own, now - Duration::days(9), 9), "минув"),
    ] {
        let r = h.act("/attention", &form(&body)).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert!(r.body.contains(words), "{words}: {}", r.body);
    }
    assert_eq!(h.count("SELECT COUNT(*) FROM delegations").await, 0);
    assert!(h
        .page("/attention")
        .await
        .contains("немає чинного доручення"));
    h.done("/attention", &form(&good)).await;
    h.licence(&h.ask(reg(REG)).await);
    assert!(h
        .page("/attention")
        .await
        .contains(">діє</span> до 09.03.2028"));
}

#[tokio::test]
async fn the_exports_by_the_command_and_by_the_page() {
    let h = harness().await;
    h.check(&[reg(REG), reg(REG2)]).await;
    h.cli(&["extend", "--register", REG, "--note", "=1+1"])
        .await
        .unwrap();
    h.ask(reg(REG)).await;
    h.cli(&["name-client", "--tax-number", TAX, "--name", "=SUM(A1)"])
        .await
        .unwrap();
    let json = h.cli(&["export"]).await.unwrap();
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["registers"].as_array().unwrap().len(), 2);
    assert_eq!(v["licences"].as_array().unwrap().len(), 3);
    assert_eq!(v["terms"][0]["to_date"], "2027-04-10");
    assert_eq!(v["terms"][0]["months"], 1);
    let text = v["licences"][2]["licence"].as_str().unwrap();
    assert_eq!(serde_json::from_str::<Licence>(text).unwrap().serial, 3);
    let csv = h.cli(&["export-registers"]).await.unwrap();
    assert_eq!(csv.lines().count(), 3);
    assert!(csv.contains("\"4000000001\",\"true\",\"12345678\",\"'=SUM(A1)\",\"licensed\",\"2027-04-10\",\"2027-04-13T21:00:00Z\""));

    let file = h.dir.path().join("all.json").display().to_string();
    h.cli(&["export", "--out", &file]).await.unwrap();
    assert!(std::fs::read_to_string(&file).unwrap().contains(REG));
    assert!(h.cli(&["export", "--out", &file]).await.is_err());

    let r = h.act("/export", "action=csv").await;
    assert_eq!((r.status, r.body), (StatusCode::OK, csv));
    let r = h.act("/export", "action=json").await;
    assert!(r.headers["content-disposition"]
        .to_str()
        .unwrap()
        .contains("licenses.json"));
    let exports = h
        .audit()
        .await
        .into_iter()
        .filter(|a| a.1 == "export")
        .map(|a| (a.0, a.2))
        .collect::<Vec<_>>();
    let want = [
        ("cli", "json"),
        ("cli", "csv"),
        ("cli", "json"),
        ("cli", "json"),
        ("page", "csv"),
        ("page", "json"),
    ]
    .map(|(a, b)| (a.to_string(), b.to_string()));
    assert_eq!(exports, want);
}

/// What anybody can send is no formula in a spreadsheet, one that splits the lines on `;`
/// included (the quotes of a comma-separated file do not hold it back there).
#[tokio::test]
async fn a_semicolon_in_a_value_begins_no_formula_in_the_csv() {
    let h = harness().await;
    let mut request = h.request(&[reg(REG)]);
    request.gateway_version = "1;=1+1;".into();
    let r = h.post_check(serde_json::to_string(&request).unwrap()).await;
    assert_eq!(r.status, StatusCode::OK);
    let csv = h.cli(&["export-registers"]).await.unwrap();
    assert!(csv.contains(",\"1;'=1+1;\","), "assertion failed: {csv}");
    for cell in csv.lines().flat_map(|line| line.split(';')) {
        let begins = cell.trim_start_matches([' ', '"']);
        assert!(
            !begins.starts_with(['=', '+', '-', '@']),
            "assertion failed: a formula: {cell}"
        );
    }
}

/// An issuing key that others than its owner can read is not used, and the error says what to do.
#[cfg(unix)]
#[test]
fn an_issuing_key_open_to_others_is_refused() {
    use prro_license_server::keys::{make_key_file, IssuingKey};
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("issuing.key");
    make_key_file(&path).unwrap();
    for (mode, fine) in [
        (0o644, false),
        (0o640, false),
        (0o602, false),
        (0o600, true),
        (0o400, true),
    ] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        match IssuingKey::load(&path) {
            Ok(key) => assert!(fine && key.is_some(), "assertion failed: {mode:o} is used"),
            Err(e) => {
                let advice = format!("chmod 600 {}", path.display());
                assert!(
                    !fine && e.to_string().contains(&advice),
                    "assertion failed: {mode:o}: {e}"
                );
            }
        }
    }
}

/// The database, its write-ahead log and the log's index are their owner's alone.
#[cfg(unix)]
#[tokio::test]
async fn nobody_else_can_read_the_database() {
    use std::os::unix::fs::PermissionsExt;
    let h = harness().await;
    h.ask(reg(REG)).await;
    for name in [
        "licenses.sqlite",
        "licenses.sqlite-wal",
        "licenses.sqlite-shm",
    ] {
        let file = std::fs::metadata(h.dir.path().join(name)).unwrap();
        assert_eq!(file.permissions().mode() & 0o777, 0o600, "{name}");
    }
}

/// «Увага»: each list shows its register and not the others'.
#[tokio::test]
async fn the_attention_page() {
    use prro_license_server::attention::{attention, DelegationSays};
    let h = harness_without_delegation("").await;
    h.delegate(100).await;
    let f = |n: u32| format!("430000000{n}");
    let (trial, short, long, asks, silent) = (f(1), f(2), f(3), f(4), f(5));
    // `long`, `short` and `silent` are paid; `trial` and `asks` are in their trials.
    h.check(&[reg(&short), reg(&long), reg(&silent)]).await;
    for (r, until) in [
        (&short, "2027-04-27"),
        (&long, "2027-04-28"),
        (&silent, "2027-12-31"),
    ] {
        h.cli(&[
            "set-until",
            "--register",
            r,
            "--until",
            until,
            "--basis",
            "paid",
        ])
        .await
        .unwrap();
    }
    h.clock.set(t("2027-04-09T08:00:00Z"));
    h.check(&[
        reg(&trial),
        reg(&short),
        reg(&long),
        CheckRegister {
            dealer_named: Some("20000001".into()),
            ..reg(&asks)
        },
    ])
    .await;
    let names = |list: &[prro_license_server::store::Register]| -> Vec<String> {
        list.iter().map(|r| r.fiscal_number.clone()).collect()
    };
    let a = attention(&h.st).await.unwrap();
    assert!(matches!(a.delegation, DelegationSays::Fine(_)));
    let new: Vec<_> = a
        .new_trials
        .iter()
        .map(|(_, by_person, r)| (*by_person, r.fiscal_number.clone()))
        .collect();
    assert_eq!(new, [(false, asks.clone()), (false, trial.clone())]);
    assert_eq!(names(&a.dealers_asked), [asks.as_str()]);
    // Silent for exactly 30 days: not over them yet.
    assert!(a.not_seen.is_empty());
    assert!(a.trials_ending.is_empty() && a.terms_ending.is_empty());

    h.clock.set(t("2027-04-20T08:00:01Z"));
    let a = attention(&h.st).await.unwrap();
    assert!(matches!(a.delegation, DelegationSays::EndsSoon(_)));
    assert!(a.new_trials.is_empty());
    assert_eq!(names(&a.trials_ending), [trial.as_str(), asks.as_str()]);
    assert_eq!(names(&a.terms_ending), [short.as_str()]);
    assert_eq!(names(&a.not_seen), [silent.as_str()]);
    let page = h.page("/attention").await;
    for r in [&trial, &asks, &short, &silent] {
        assert!(page.contains(&of(r)), "{r}");
    }
    // A dealer a check named is nobody's word yet, and both pages say so.
    for page in [&page, &h.page(&of(&asks)).await] {
        assert!(page.contains("спершу спитайте клієнта"));
    }
    assert!(!page.contains(&of(&long)));
}
