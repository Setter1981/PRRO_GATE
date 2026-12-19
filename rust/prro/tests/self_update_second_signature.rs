//! The second signature on the gateway's own releases (design
//! `2026-12-19-component-updates.md` §12.2) — release R: published and OBSERVED, never
//! required — through the gateway's public surface:
//!
//! * the test build's rehearsal-root seam is the shared crate's — the same variable,
//!   `PRRO_TEST_RELEASE_ROOT`, that the release tool's test build reads — and it rides with the
//!   one-key seam `PRRO_TEST_RELEASE_PUBLIC_KEY`, which keeps working unchanged;
//! * `prro admin update status` (the control channel's answer) names what the second file
//!   showed, after a check against a local stub update source; the release is staged exactly as
//!   without it.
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
/// and the check stages the release exactly as it would without the second file.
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
        status
            .stdout
            .contains(&"staged=0.2.0 (urgent)".to_string()),
        "{status:?}"
    );
}
