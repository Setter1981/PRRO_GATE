//! The issuing key and the delegations it issues under.
//!
//! The ROOT private key is never on the server: [`make_delegation`] runs on the owner's own
//! machine (`prro-licenses delegation make`), and only its output comes here.

use std::io::{Read, Write};
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use prro_license_contract::{
    verify_delegation, Delegation, Refusal, DELEGATION_SCHEMA, PURPOSE_LICENCE,
};
use prro_release_trust::{from_hex, generate_key_pair, public_key_of, sign_manifest, to_hex};
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqliteConnection};

use crate::actions::{audit, Fail, NotDone};
use crate::state::AppState;
use crate::util::{ts, whole_second};

/// The longest delegation `delegation make` signs, in days.
pub const MAX_DELEGATION_DAYS: u32 = 1100;

/// The server's private key. Never logged or shown (it has no `Debug`).
pub struct IssuingKey {
    pkcs8: Vec<u8>,
    public_hex: String,
}

impl IssuingKey {
    /// `None` — there is no such file. A file that is not a key is an error, and so is (on Unix)
    /// one that others than its owner can reach.
    pub fn load(path: &Path) -> anyhow::Result<Option<Self>> {
        let failed = |e| anyhow::anyhow!("the issuing key {}: {e}", path.display());
        let mut file = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(failed(e)),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = file.metadata().map_err(failed)?.permissions().mode();
            anyhow::ensure!(
                mode & 0o077 == 0,
                "the issuing key {0} is open to others than its owner: chmod 600 {0}",
                path.display()
            );
        }
        let mut pkcs8 = Vec::new();
        file.read_to_end(&mut pkcs8).map_err(failed)?;
        let public = public_key_of(&pkcs8)
            .map_err(|e| anyhow::anyhow!("the issuing key {}: {e}", path.display()))?;
        Ok(Some(Self {
            pkcs8,
            public_hex: to_hex(&public),
        }))
    }

    /// The public half, 64 hex digits.
    pub fn public_hex(&self) -> &str {
        &self.public_hex
    }

    pub fn sign(&self, text: &str) -> String {
        sign_text(&self.pkcs8, text).expect("the key was loaded as an Ed25519 key")
    }
}

fn sign_text(pkcs8: &[u8], text: &str) -> Result<String, String> {
    Ok(sign_manifest(pkcs8, text.as_bytes())?
        .trim_end()
        .to_string())
}

/// Write a new file that only its owner may read; an existing one is never touched.
pub fn write_new_file(path: &Path, bytes: &[u8], secret: bool) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if secret {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = secret;
    let mut f = opts.open(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

/// Make the issuing key's file (never over an existing one); its public half, in hex.
pub fn make_key_file(path: &Path) -> anyhow::Result<String> {
    let (pkcs8, public) = generate_key_pair().map_err(|e| anyhow::anyhow!(e))?;
    write_new_file(path, &pkcs8, true).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    Ok(to_hex(&public))
}

/// What `delegation make` writes and `delegation install` reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedDelegation {
    /// The exact signed text.
    pub delegation: String,
    pub delegation_signature: String,
}

/// Sign a delegation for `issuing_key` with the root key: from `now`, for `days`.
pub fn make_delegation(
    root_pkcs8: &[u8],
    issuing_key: &str,
    now: DateTime<Utc>,
    days: u32,
) -> anyhow::Result<SignedDelegation> {
    let issuing = from_hex::<32>(issuing_key.trim())
        .ok_or_else(|| anyhow::anyhow!("the issuing key is not 64 hex digits"))?;
    anyhow::ensure!(
        (1..=MAX_DELEGATION_DAYS).contains(&days),
        "the term is 1 to {MAX_DELEGATION_DAYS} days"
    );
    let root = public_key_of(root_pkcs8).map_err(|e| anyhow::anyhow!("the root key: {e}"))?;
    anyhow::ensure!(
        root != issuing,
        "the issuing key is the root key itself: the root key must not be on the server"
    );
    let now = whole_second(now);
    let text = serde_json::to_string(&Delegation {
        schema: DELEGATION_SCHEMA,
        purpose: PURPOSE_LICENCE.into(),
        issuing_key: to_hex(&issuing),
        valid_from: now,
        valid_to: now + Duration::days(i64::from(days)),
    })?;
    let signature = sign_text(root_pkcs8, &text).map_err(|e| anyhow::anyhow!(e))?;
    verify_delegation(&text, &signature, &[root])?;
    Ok(SignedDelegation {
        delegation: text,
        delegation_signature: signature,
    })
}

/// Install a delegation: genuine by the roots this program knows, for THIS server's key, and not
/// over. Its end.
pub async fn install_delegation(st: &AppState, who: &str, file: &str) -> Result<Delegation, Fail> {
    let signed: SignedDelegation =
        serde_json::from_str(file.trim()).map_err(|_| NotDone::NotADelegation)?;
    let signature = signed.delegation_signature.trim();
    let (d, _) = verify_delegation(&signed.delegation, signature, &st.roots)
        .map_err(NotDone::DelegationRefused)?;
    let key = st.key.as_ref().ok_or(NotDone::NoIssuingKey)?;
    if !d.issuing_key.eq_ignore_ascii_case(key.public_hex()) {
        return Err(NotDone::DelegationOfAnotherKey.into());
    }
    let now = st.now();
    if d.valid_to <= now || d.valid_to <= d.valid_from {
        return Err(NotDone::DelegationOver.into());
    }
    let mut tx = st.write().await?;
    sqlx::query(
        "INSERT INTO delegations (installed_at, installed_by, delegation, signature, \
         issuing_key, valid_from, valid_to) VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(ts(now))
    .bind(who)
    .bind(&signed.delegation)
    .bind(signature)
    .bind(key.public_hex())
    .bind(ts(d.valid_from))
    .bind(ts(d.valid_to))
    .execute(&mut *tx)
    .await?;
    let detail = format!("{} .. {}", ts(d.valid_from), ts(d.valid_to));
    audit(
        &mut tx,
        now,
        who,
        "delegation_install",
        &d.issuing_key,
        &detail,
    )
    .await?;
    tx.commit().await?;
    Ok(d)
}

/// The delegation licences are issued under now.
pub struct InForce {
    pub id: i64,
    pub text: String,
    pub signature: String,
    pub valid_to: DateTime<Utc>,
}

/// The newest installed delegation that is in force, is for the key this server holds, and is
/// still believed by the roots this program knows. `None` — nothing is issued.
pub async fn delegation_in_force(
    conn: &mut SqliteConnection,
    st: &AppState,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<InForce>> {
    let Some(key) = &st.key else {
        return Ok(None);
    };
    let rows = sqlx::query(
        "SELECT id, delegation, signature FROM delegations \
         WHERE issuing_key = ? AND valid_from <= ? AND valid_to > ? ORDER BY id DESC",
    )
    .bind(key.public_hex())
    .bind(ts(now))
    .bind(ts(now))
    .fetch_all(conn)
    .await?;
    for r in rows {
        let (text, signature): (String, String) = (r.get(1), r.get(2));
        let found: Result<_, Refusal> = verify_delegation(&text, &signature, &st.roots);
        match found {
            Ok((d, _)) => {
                return Ok(Some(InForce {
                    id: r.get(0),
                    text,
                    signature,
                    valid_to: d.valid_to,
                }))
            }
            Err(e) => tracing::error!(error = %e, "an installed delegation is not believed"),
        }
    }
    Ok(None)
}
