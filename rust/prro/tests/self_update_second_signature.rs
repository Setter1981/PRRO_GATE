//! The second signature on the gateway's own releases (design
//! `2026-12-19-component-updates.md` §12.2) — REQUIRED from this build on — through the
//! gateway's public surface:
//!
//! * the test build's rehearsal-root seam is the shared crate's — the same variable,
//!   `PRRO_TEST_RELEASE_ROOT`, that the release tool's test build reads — and it rides with the
//!   one-key seam `PRRO_TEST_RELEASE_PUBLIC_KEY`, which keeps working unchanged;
//! * `prro admin update status` (the control channel's answer) names what the second file
//!   showed, after a check against a local stub update source;
//! * every way to a downloaded, staged or installed package goes through the one decision,
//!   `second_signature::may_install` (a source pin);
//! * a release that keeps waiting for its second signature reaches the problem journal the
//!   way its neighbour, a package not tried again, does: from its WARNING audit row, written
//!   once per release and answer — not once per check.
//!
//! Each test that touches the environment is alone in its process (nextest runs every test in
//! a process of its own).

use std::sync::Arc;

use prro::config::UpdatesCfg;
use prro::update::apply::Layout;
use prro::update::controller::{answer, QuietProbe, UpdateController, UpdateRequest};
use prro::update::decision::Snapshot;
use prro::update::manifest::{
    generate_key_pair, manifest_for_package, sign_manifest, to_hex, ReleaseFacts, TrustRoot,
};
use prro::update::serve::ServeOptions;
use prro::update::{Trust, Urgency};

const ROOT_ENV: &str = "PRRO_TEST_RELEASE_ROOT";
const KEY_ENV: &str = "PRRO_TEST_RELEASE_PUBLIC_KEY";

/// The gateway's test build takes the rehearsal root the shared crate's seam names — with
/// the one-key seam or without it — and the compiled-in root when the variable is absent. The
/// seam replaces the keys, never the threshold.
#[test]
fn the_gateways_test_build_takes_the_rehearsal_root_the_release_tool_takes() {
    assert_eq!(ROOT_ENV, prro_release_trust::REHEARSAL_ROOT_ENV);
    let keys: Vec<[u8; 32]> = (0..3).map(|_| generate_key_pair().unwrap().1).collect();
    let value = keys
        .iter()
        .map(|k| to_hex(k.as_slice()))
        .collect::<Vec<_>>()
        .join(",");
    let exe = std::path::PathBuf::from("/nonexistent/prro");

    std::env::remove_var(KEY_ENV);
    std::env::set_var(ROOT_ENV, &value);
    let seamed = ServeOptions::production(exe.clone());
    assert_eq!(seamed.trust.root().keys(), keys.as_slice());
    assert_eq!(seamed.trust.root().threshold(), 2);
    assert!(seamed.trust.root().is_rehearsal());
    assert_eq!(seamed.trust.root(), &prro_release_trust::release_root());

    // With the one-key seam as well: that key is the old rule's one key, as before, and the
    // rehearsal root rides with it.
    std::env::set_var(KEY_ENV, to_hex(&keys[0]));
    let both = ServeOptions::production(exe.clone());
    assert_eq!(both.trust.root().keys(), keys.as_slice());
    assert!(both.trust.has_keys());

    std::env::remove_var(ROOT_ENV);
    std::env::remove_var(KEY_ENV);
    let plain = ServeOptions::production(exe);
    assert_eq!(plain.trust.root(), &TrustRoot::production());
    assert!(!plain.trust.root().is_rehearsal());
}

struct Quiet;

#[async_trait::async_trait]
impl QuietProbe for Quiet {
    async fn snapshot(&self) -> anyhow::Result<Snapshot> {
        Ok(Snapshot::default())
    }
}

/// `prro admin update status` names the second file's answer for the release the check
/// accepted — "enough" for A in `.sig` and B in `.sig2` under a rehearsal root {A, B, C} —
/// and the check stages the release (enough: nothing waits).
#[tokio::test(flavor = "multi_thread")]
async fn the_status_names_what_the_second_signature_showed() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let (a, b, c) = (
        generate_key_pair().unwrap(),
        generate_key_pair().unwrap(),
        generate_key_pair().unwrap(),
    );
    let dir = tempfile::tempdir().unwrap();
    let package = dir.path().join("pkg");
    std::fs::write(&package, b"package two").unwrap();
    let manifest = manifest_for_package(
        &package,
        &ReleaseFacts {
            version: "0.2.0".parse().unwrap(),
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
    let server = MockServer::start().await;
    for (p, body) in [
        ("/rel/manifest.json", bytes.clone()),
        (
            "/rel/manifest.json.sig",
            sign_manifest(&a.0, &bytes).unwrap().into_bytes(),
        ),
        (
            "/rel/manifest.json.sig2",
            sign_manifest(&b.0, &bytes).unwrap().into_bytes(),
        ),
        ("/rel/pkg", b"package two".to_vec()),
    ] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .mount(&server)
            .await;
    }
    let controller = UpdateController::new(
        UpdatesCfg {
            enabled: true,
            manifest_url: Some(format!("{}/rel/manifest.json", server.uri())),
            ..UpdatesCfg::default()
        },
        Layout {
            exe: dir.path().join("prro"),
            staging_dir: dir.path().join("staging"),
            db_path: dir.path().join("m.db"),
            secure_db_path: dir.path().join("s.db"),
        },
        Trust::for_test(vec![a.1], "0.0.1".parse().unwrap(), "t")
            .with_root(TrustRoot::rehearsal(vec![a.1, b.1, c.1])),
        dir.path().join("prro.toml"),
    );
    let pool = prro::db::open_pool(&dir.path().join("m.db")).await.unwrap();
    controller.attach(Arc::new(Quiet), pool);

    let status = answer(&controller, UpdateRequest::Status).await;
    assert!(
        status.stdout.contains(&"second_signature=-".to_string()),
        "{status:?}"
    );
    let checked = answer(&controller, UpdateRequest::Check).await;
    assert_eq!(
        checked.stdout,
        vec!["UPDATE_CHECK OK 0.2.0 (urgent) is downloaded, verified and staged".to_string()],
        "{checked:?}"
    );
    let status = answer(&controller, UpdateRequest::Status).await;
    assert_eq!(status.exit_code, 0);
    assert!(
        status.stdout.contains(
            &"second_signature=0.2.0: enough: 2 distinct keys of the trust root verify \
              (2 needed)"
                .to_string()
        ),
        "{status:?}"
    );
    assert!(
        status.stdout.contains(&"staged=0.2.0 (urgent)".to_string()),
        "{status:?}"
    );
    assert!(
        !status.stdout.iter().any(|l| l.starts_with("install=")),
        "{status:?}"
    );
}

// ─── every path asks the one decision (a source pin) ───

fn src_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read src dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// A file's production code: everything before its `#[cfg(test)] mod tests`.
fn production(text: &str) -> &str {
    text.find("\n#[cfg(test)]\nmod tests")
        .map_or(text, |end| &text[..end])
}

/// A comment or a doc-comment line: a mention, not a call.
fn is_prose(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("//") || t.starts_with("/*") || t.starts_with('*')
}

/// Every non-prose production line of `src` that contains `needle`: (file, line).
fn calls(files: &[(String, String)], needle: &str) -> Vec<(String, String)> {
    files
        .iter()
        .flat_map(|(rel, text)| {
            production(text)
                .lines()
                .filter(|l| !is_prose(l) && l.contains(needle))
                .map(move |l| (rel.clone(), l.trim().to_string()))
        })
        .collect()
}

/// The body of the method `signature` (indented four spaces, as in an `impl`).
fn body<'a>(text: &'a str, signature: &str) -> &'a str {
    let start = text
        .find(signature)
        .unwrap_or_else(|| panic!("no `{signature}` — renamed? this pin proves nothing then"));
    let end = text[start..]
        .find("\n    }\n")
        .unwrap_or_else(|| panic!("no end of `{signature}`"));
    &text[start..start + end]
}

/// `needle`'s place in `text`, which must hold it.
fn at(text: &str, needle: &str, what: &str) -> usize {
    text.find(needle)
        .unwrap_or_else(|| panic!("{what}: no `{needle}`"))
}

/// Every way to a downloaded, staged or installed package goes through the ONE decision,
/// `second_signature::may_install` (in the style of `shift_force_seam_has_no_production_
/// caller`):
///
/// * the package is downloaded at exactly one place (`fetch::download(`, over the shared
///   crate's download, which nothing else calls), inside the check — and there, after the old
///   rule (`verify_manifest`, in `verdict_on_manifest`), then the second signature
///   (`observe_second_signature`), then the decision; nothing about the package (staged,
///   failed, downloaded) comes before it;
/// * the install is asked for at exactly one place (`self.install.send_replace(Some(`), inside
///   `install`, after the decision; the one install (`apply::install(`) is fed only by what
///   that request gave (`take_install_request`);
/// * the operator's two entrances — the command line's `answer` and the admin page's button —
///   both call `install_by_operator(` (which is `install`), and nothing else in `src` calls the
///   controller's `.install()` but the loop, `install_by_operator` itself and the start
///   (`install_at_start`, slice G: a release staged before the start, its signed files read
///   from disk — the old rule first, then the decision over the kept `.sig2`, then `install`).
#[test]
fn every_install_stage_and_download_goes_through_the_one_decision() {
    let root = src_root();
    let mut paths = Vec::new();
    rs_files(&root, &mut paths);
    assert!(paths.len() > 50, "the walker found {} files", paths.len());
    let files: Vec<(String, String)> = paths
        .iter()
        .map(|p| {
            let rel = p
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            (rel, std::fs::read_to_string(p).unwrap())
        })
        .collect();
    let file = |rel: &str| {
        production(
            &files
                .iter()
                .find(|(r, _)| r == rel)
                .unwrap_or_else(|| panic!("no {rel}"))
                .1,
        )
        .to_string()
    };
    let at_file = |found: Vec<(String, String)>| -> Vec<String> {
        found.into_iter().map(|(rel, _)| rel).collect()
    };

    // The package's download.
    let downloads = calls(&files, "download(");
    let mut sorted: Vec<(String, String)> = downloads
        .iter()
        .map(|(rel, line)| {
            let form = [
                "fn download(",
                "prro_release_trust::download(",
                "fetch::download(",
            ]
            .into_iter()
            .find(|f| line.contains(f))
            .unwrap_or_else(|| panic!("another download in {rel}: {line}"));
            (rel.clone(), form.to_string())
        })
        .collect();
    sorted.sort();
    assert_eq!(
        sorted,
        vec![
            (
                "update/controller.rs".to_string(),
                "fetch::download(".to_string()
            ),
            ("update/fetch.rs".to_string(), "fn download(".to_string()),
            (
                "update/fetch.rs".to_string(),
                "prro_release_trust::download(".to_string()
            ),
        ],
        "the package is downloaded at one place only: {downloads:?}"
    );
    let controller = file("update/controller.rs");
    let check = body(&controller, "async fn check_inner(");
    let decision = at(check, "second_signature::may_install(", "check_inner");
    // The old rule, shared with the start's install (slice G).
    assert!(body(&controller, "async fn verdict_on_manifest(").contains("verify_manifest("));
    assert!(
        at(check, ".verdict_on_manifest(", "check_inner")
            < at(check, ".observe_second_signature(", "check_inner"),
        "the old rule first"
    );
    assert!(
        at(check, ".observe_second_signature(", "check_inner") < decision,
        "the second signature, then the decision"
    );
    for about_the_package in ["self.staged()", "failed_package", "fetch::download("] {
        assert!(
            decision < at(check, about_the_package, "check_inner"),
            "`{about_the_package}` before the decision"
        );
    }
    assert_eq!(
        at_file(calls(&files, "self.check_inner(")),
        vec!["update/controller.rs"]
    );

    // The install request and the install: one request, whatever the receiver is called.
    assert_eq!(
        calls(&files, "install.send_replace(Some("),
        vec![(
            "update/controller.rs".to_string(),
            "self.install.send_replace(Some(staged));".to_string()
        )]
    );
    let install = body(&controller, "pub async fn install(&self)");
    assert!(
        at(install, "second_signature::may_install(", "install")
            < at(install, "self.install.send_replace(Some(", "install"),
        "the decision, then the request"
    );
    assert_eq!(
        at_file(calls(&files, "apply::install(")),
        vec!["update/serve.rs"]
    );
    let serve = file("update/serve.rs");
    assert!(
        at(&serve, "controller.take_install_request()", "serve")
            < at(&serve, "apply::install(", "serve")
    );

    // The operator's entrances.
    let mut entrances = at_file(
        calls(&files, "install_by_operator(")
            .into_iter()
            .filter(|(_, l)| !l.contains("pub async fn install_by_operator("))
            .collect(),
    );
    entrances.sort();
    assert_eq!(
        entrances,
        vec!["admin_ui/gateway.rs", "update/controller.rs"],
        "the command line's `answer` and the admin page's button"
    );
    assert!(body(&controller, "pub async fn answer(").contains("install_by_operator("));
    assert_eq!(
        at_file(calls(&files, ".install().await")),
        vec![
            "update/controller.rs",
            "update/controller.rs",
            "update/controller.rs"
        ],
        "the loop, `install_by_operator` and the start only"
    );
    assert!(body(&controller, "async fn install_when_quiet(").contains("self.install().await"));
    assert!(body(&controller, "pub async fn install_by_operator(").contains("self.install().await"));
    // The start: the old rule, then the decision over the kept second signature file, then the
    // one install.
    let start = body(&controller, "pub async fn install_at_start(");
    assert!(
        at(start, ".verdict_on_manifest(", "install_at_start")
            < at(start, "second_signature::may_install(", "install_at_start")
    );
    assert!(
        at(start, "second_signature::may_install(", "install_at_start")
            < at(start, "self.install().await", "install_at_start")
    );
}

// ─── the problem journal: a release that keeps waiting ───

/// A release that waits for its second signature, checked again and again, reaches the
/// problem journal as ONE problem (`UPDATE_SECOND_SIGNATURE`, from its WARNING audit row,
/// written once per release and answer) — as a package not tried again does
/// (`UPDATE_NOT_RETRIED`) — not as one per check.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_that_keeps_waiting_is_one_problem_in_the_journal() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let (a, b) = (generate_key_pair().unwrap(), generate_key_pair().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let package = dir.path().join("pkg");
    std::fs::write(&package, b"package two").unwrap();
    let manifest = manifest_for_package(
        &package,
        &ReleaseFacts {
            version: "0.2.0".parse().unwrap(),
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
    let server = MockServer::start().await;
    for (p, body) in [
        ("/rel/manifest.json", bytes.clone()),
        (
            "/rel/manifest.json.sig",
            sign_manifest(&a.0, &bytes).unwrap().into_bytes(),
        ),
        ("/rel/pkg", b"package two".to_vec()),
    ] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .mount(&server)
            .await;
    }
    let controller = UpdateController::new(
        UpdatesCfg {
            enabled: true,
            manifest_url: Some(format!("{}/rel/manifest.json", server.uri())),
            ..UpdatesCfg::default()
        },
        Layout {
            exe: dir.path().join("prro"),
            staging_dir: dir.path().join("staging"),
            db_path: dir.path().join("m.db"),
            secure_db_path: dir.path().join("s.db"),
        },
        Trust::for_test(vec![a.1], "0.0.1".parse().unwrap(), "t")
            .with_root(TrustRoot::rehearsal(vec![a.1, b.1])),
        dir.path().join("prro.toml"),
    );
    let pool = prro::db::open_pool(&dir.path().join("m.db")).await.unwrap();
    controller.attach(Arc::new(Quiet), pool.clone());
    for _ in 0..3 {
        let r = controller.check().await.unwrap_err();
        assert!(
            r.starts_with("release 0.2.0 waits for the second signature (missing)"),
            "{r}"
        );
    }
    let mut journal = prro::problems::journal::Journal::new(
        pool.clone(),
        prro::problems::journal::Thresholds::from_cfg(&prro::config::ProblemsCfg::default()),
        Arc::new(prro::services::time_budget::SystemClock),
    );
    journal.tick().await.unwrap();
    let rows = prro::problems::store::list(&pool, None).await.unwrap();
    let waiting: Vec<_> = rows
        .iter()
        .filter(|r| r.kind == "UPDATE_SECOND_SIGNATURE")
        .collect();
    assert_eq!(waiting.len(), 1, "{rows:#?}");
    assert_eq!(
        waiting[0].count, 1,
        "one problem, not one per check: {rows:#?}"
    );
    assert_eq!(waiting[0].source, "AUDIT");
    // The row's code tells a wait from a bad signature (the next test).
    assert_eq!(waiting[0].code, "SECOND_SIGNATURE_MISSING");
    assert_eq!(waiting[0].class, "ENVIRONMENT");
    // Nothing was downloaded meanwhile.
    let asked: usize = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/rel/pkg")
        .count();
    assert_eq!(asked, 0);
}

/// What the journal says of a release whose second signature file the source answers with `second`
/// (`None` — it has none): the audit row's `result`, and the journal's `code` and `class`.
async fn journaled(
    signer: &[u8],
    root: Vec<[u8; 32]>,
    second: Option<wiremock::ResponseTemplate>,
) -> (String, String, String) {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let dir = tempfile::tempdir().unwrap();
    let package = dir.path().join("pkg");
    std::fs::write(&package, b"package two").unwrap();
    let bytes = manifest_bytes(&package);
    let sig = sign_manifest(signer, &bytes).unwrap().into_bytes();
    let server = MockServer::start().await;
    let ok = |body: Vec<u8>| Some(ResponseTemplate::new(200).set_body_bytes(body));
    for (p, answer) in [
        ("/rel/manifest.json", ok(bytes)),
        ("/rel/manifest.json.sig", ok(sig)),
        ("/rel/manifest.json.sig2", second),
    ] {
        if let Some(answer) = answer {
            Mock::given(method("GET"))
                .and(path(p))
                .respond_with(answer)
                .mount(&server)
                .await;
        }
    }
    let controller = UpdateController::new(
        UpdatesCfg {
            enabled: true,
            manifest_url: Some(format!("{}/rel/manifest.json", server.uri())),
            ..UpdatesCfg::default()
        },
        Layout {
            exe: dir.path().join("prro"),
            staging_dir: dir.path().join("staging"),
            db_path: dir.path().join("m.db"),
            secure_db_path: dir.path().join("s.db"),
        },
        Trust::for_test(vec![root[0]], "0.0.1".parse().unwrap(), "t")
            .with_root(TrustRoot::rehearsal(root)),
        dir.path().join("prro.toml"),
    );
    let pool = prro::db::open_pool(&dir.path().join("m.db")).await.unwrap();
    controller.attach(Arc::new(Quiet), pool.clone());
    controller.check().await.expect_err("the release waits");
    let payload: String = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log WHERE event_type = 'UPDATE_SECOND_SIGNATURE'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    let mut journal = prro::problems::journal::Journal::new(
        pool.clone(),
        prro::problems::journal::Thresholds::from_cfg(&prro::config::ProblemsCfg::default()),
        Arc::new(prro::services::time_budget::SystemClock),
    );
    journal.tick().await.unwrap();
    let mut rows = prro::problems::store::list(&pool, None).await.unwrap();
    rows.retain(|r| r.kind == "UPDATE_SECOND_SIGNATURE");
    assert_eq!(rows.len(), 1, "{rows:#?}");
    let row = rows.remove(0);
    assert_eq!(payload["code"], row.code.as_str(), "the row's own code");
    let result = payload["result"].as_str().unwrap().to_string();
    (result, row.code, row.class)
}

fn manifest_bytes(package: &std::path::Path) -> Vec<u8> {
    let manifest = manifest_for_package(
        package,
        &ReleaseFacts {
            version: "0.2.0".parse().unwrap(),
            urgency: Urgency::Urgent,
            package_url: "pkg".into(),
            target: "t".into(),
            min_from_version: None,
            notes: String::new(),
            issued_at: "2026-12-11T00:00:00Z".into(),
        },
    )
    .unwrap();
    serde_json::to_vec_pretty(&manifest).unwrap()
}

/// Every answer of the second signature has a code of its own, and the journal's class goes by it:
/// a signature not published yet or not fetched is a wait — not our defect; one that is there and is
/// not good was made so by whoever publishes the releases — ours.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_for_the_second_signature_is_not_a_bad_one_in_the_journal() {
    use wiremock::ResponseTemplate;

    let (a, b) = (generate_key_pair().unwrap(), generate_key_pair().unwrap());
    let root = vec![a.1, b.1];
    let dir = tempfile::tempdir().unwrap();
    let package = dir.path().join("pkg");
    std::fs::write(&package, b"package two").unwrap();
    let the_same_key_again = sign_manifest(&a.0, &manifest_bytes(&package)).unwrap();
    for (second, result, code, class) in [
        (None, "missing", "SECOND_SIGNATURE_MISSING", "ENVIRONMENT"),
        (
            Some(ResponseTemplate::new(500)),
            "unfetchable",
            "SECOND_SIGNATURE_UNFETCHABLE",
            "ENVIRONMENT",
        ),
        (
            Some(ResponseTemplate::new(200).set_body_string("ed25519 00\n")),
            "refused",
            "SECOND_SIGNATURE_REFUSED",
            "OUR_DEFECT",
        ),
        (
            Some(ResponseTemplate::new(200).set_body_string(the_same_key_again)),
            "not_enough",
            "SECOND_SIGNATURE_NOT_ENOUGH",
            "OUR_DEFECT",
        ),
    ] {
        assert_eq!(
            journaled(&a.0, root.clone(), second).await,
            (result.into(), code.into(), class.into())
        );
    }
}
