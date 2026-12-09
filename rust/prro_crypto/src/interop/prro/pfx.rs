//! PKCS#12 / PFX / ZS2 private-key container reader.
//!
//! Standard RFC 7292 PFX envelope with **Ukrainian DSTU/GOST algorithms**
//! inside (PBES2 with PBKDF2-HMAC-GOST34311 for key derivation, GOST
//! 28147 in CFB mode for the content cipher). АЦСК "Україна" ships its
//! key files as `.ZS2` — the `Z` prefix is the only thing that
//! distinguishes them from a plain `.pfx`; the bytes are RFC-compliant
//! PKCS#12.
//!
//! ## ASN.1 layout (port of jkurwa `lib/spec/{pfx,pbes}.js`)
//!
//! ```text
//! PFX ::= SEQUENCE {
//!     version    INTEGER {v3(3)},
//!     authSafe   ContentInfo,                  -- {id-data, [0] OCTET STRING data}
//!     macData    MacData OPTIONAL              -- ignored here
//! }
//!
//! AuthenticatedSafe ::= SEQUENCE OF ContentInfo
//!                                     -- each: id-data OR id-encryptedData
//!
//! SafeContents ::= SEQUENCE OF SafeBag
//!
//! SafeBag ::= SEQUENCE {
//!     bagId     OBJECT IDENTIFIER,
//!     bagValue  [0] EXPLICIT ANY DEFINED BY bagId,
//!     bagAttributes SET OF Attribute OPTIONAL
//! }
//! -- For our path: bagId = pkcs-12-pkcs8ShroudedKeyBag (1.2.840.113549.1.12.10.1.2)
//! --               bagValue = EncryptedPrivateKeyInfo (PBES2)
//! ```
//!
//! ## Decryption flow
//!
//! 1. Walk PFX → AuthenticatedSafe → first ShroudedKeyBag.
//! 2. The bag's value is a PBES2 `EncryptedPrivateKeyInfo`:
//!    - `algorithm` SEQUENCE encodes `(salt, iters, IV, S-box DKE)`.
//!    - `encryptedContent` OCTET STRING is the ciphertext.
//! 3. Derive a 32-byte session key with [`pbkdf2_hmac_gost34311`]
//!    (`(password, salt, iters)`).
//! 4. Decrypt the content with [`gost28147_cfb_decrypt`]
//!    (`(key, IV, DKE-packed-sbox)`).
//! 5. The plaintext is a DER-encoded `DstuPrivkey` SEQUENCE; pass it to
//!    [`crate::interop::prro::der::extract_param_d`] to pull `param_d`.
//!
//! Newer containers (UAPKI-family tooling) use a second PBES2 variant, chosen
//! by the encryption-scheme OID: PBKDF2 with the DSTU 7564 KMAC-256 PRF
//! (`1.2.804.2.1.1.1.1.2.2.4`) and DSTU 7624 (Kalyna) 256/256 CBC
//! (`1.2.804.2.1.1.1.1.1.3.5.2`, parameters = a 32-byte IV), block-padded —
//! see `decrypt_dstu7624_cbc_256`. Any other cipher or PRF is refused with
//! [`PfxError::UnsupportedAlgorithm`], a sentence naming the OID.

use crate::core::hash::kalyna;
use crate::interop::prro::der::{
    self, DerError, Reader, TAG_INTEGER, TAG_NULL, TAG_OCTET_STRING, TAG_OID, TAG_SEQUENCE,
};
use crate::interop::prro::pbe::{
    gost28147_cfb_decrypt_any_len, pbkdf2_hmac_gost34311, pbkdf2_kmac_kupyna256,
};

#[derive(Debug, thiserror::Error)]
pub enum PfxError {
    #[error("ASN.1: {0}")]
    Der(#[from] DerError),
    #[error("not a PKCS#12 PFX (version {0} != 3)")]
    BadVersion(i64),
    #[error("PFX has no ShroudedKeyBag (no DSTU private key inside)")]
    NoKeyBag,
    #[error("PBES2 decode: {0}")]
    Pbes2(String),
    /// The container is encrypted with a cipher or key derivation this build
    /// cannot decrypt. Holds the whole operator sentence (OID included, for
    /// support) so that a `{:?}` rendering — which is what the gateway's key
    /// loader writes — still reads as one.
    #[error("{0}")]
    UnsupportedAlgorithm(String),
    #[error("salt/IV/sbox sizes wrong: salt={salt}, iv={iv}, sbox={sbox}")]
    BadParamSizes { salt: usize, iv: usize, sbox: usize },
    #[error(
        "decrypted content failed inner DSTU privkey parse — wrong password or corrupt container"
    )]
    BadPassword,
}

/// Result of a successful PFX/ZS2 parse.
///
/// **Secret material.** `param_d` is the DSTU 4145 private scalar —
/// wrapped in `zeroize::Zeroizing` so it's wiped on drop automatically,
/// without blocking callers from moving `certs` out of the struct.
/// Custom `Debug` redacts the secret bytes.
#[derive(Clone)]
pub struct PfxParsed {
    /// DSTU 4145 private scalar bytes.
    pub param_d: zeroize::Zeroizing<Vec<u8>>,
    /// Embedded certificates (any `pkcs-12-certBag` entries that travel
    /// with the key). Empty for containers that ship only the encrypted
    /// key bag.
    pub certs: Vec<Vec<u8>>,
}

impl std::fmt::Debug for PfxParsed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PfxParsed")
            .field("param_d", &"<redacted>")
            .field("certs", &format_args!("[{} cert(s)]", self.certs.len()))
            .finish()
    }
}

// ─── OID constants (DER-encoded byte strings) ──────────────────────────────
//
// Comparing OIDs as raw bytes avoids dragging in an OID arc parser; the
// shapes are short and the universe of relevant OIDs is small.

/// `id-data` (1.2.840.113549.1.7.1) — wraps a SafeContents blob.
const OID_PKCS7_DATA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x01];
/// `pkcs-12-pkcs8ShroudedKeyBag` (1.2.840.113549.1.12.10.1.2) — the
/// SafeBag kind that carries an EncryptedPrivateKeyInfo.
const OID_SHROUDED_KEY_BAG: &[u8] = &[
    0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x0C, 0x0A, 0x01, 0x02,
];
/// `pkcs-12-certBag` (1.2.840.113549.1.12.10.1.3) — a bag carrying an
/// X.509 cert. We collect these for downstream callers that want the
/// cert chain embedded in the container.
const OID_CERT_BAG: &[u8] = &[
    0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x0C, 0x0A, 0x01, 0x03,
];
/// `pkcs5-pbes2` (1.2.840.113549.1.5.13).
const OID_PBES2: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x05, 0x0D];
/// `pkcs5-pbkdf2` (1.2.840.113549.1.5.12).
const OID_PBKDF2: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x05, 0x0C];
/// `id-dstu7624cbc-256` (1.2.804.2.1.1.1.1.1.3.5.2) — DSTU 7624 (Kalyna) in
/// CBC mode, 256-bit block, 256-bit key (UAPKI `OID_DSTU7624_256_CBC`,
/// Bouncy Castle `UAObjectIdentifiers.dstu7624cbc_256`). Parameters: an IV only.
const OID_DSTU7624_CBC_256: &[u8] = &[
    0x2A, 0x86, 0x24, 0x02, 0x01, 0x01, 0x01, 0x01, 0x01, 0x03, 0x05, 0x02,
];
/// `id-dstu7564mac-256` (1.2.804.2.1.1.1.1.2.2.4) — the DSTU 7564 (Kupyna)
/// 256-bit keyed mode (KMAC), used as the PBKDF2 PRF (UAPKI
/// `OID_DSTU7564_256_MAC` → `pbkdf2_dstu7564kmac`).
const OID_DSTU7564_KMAC_256: &[u8] = &[
    0x2A, 0x86, 0x24, 0x02, 0x01, 0x01, 0x01, 0x01, 0x02, 0x02, 0x04,
];
/// `hmacWithSHA1` (1.2.840.113549.2.7) — the PBKDF2 PRF when none is named.
const OID_HMAC_SHA1: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x02, 0x07];

/// The operator-facing refusal for an algorithm this build does not implement.
fn unsupported(role: &str, oid: &[u8]) -> PfxError {
    PfxError::UnsupportedAlgorithm(format!(
        "the key container is encrypted with an algorithm this gateway does not support \
         ({role} OID {})",
        crate::cms::envelope::format_oid_dotted(oid)
    ))
}

// ─── Public entry point ────────────────────────────────────────────────────

/// Parse a PKCS#12 / PFX / ZS2 container with the given password.
pub fn parse(data: &[u8], password: &[u8]) -> Result<PfxParsed, PfxError> {
    // PFX SEQUENCE { version INTEGER, authSafe ContentInfo, macData OPTIONAL }
    let mut outer = Reader::new(data);
    let pfx_body = outer.expect(TAG_SEQUENCE)?;
    let mut pfx = Reader::new(pfx_body);

    let version_bytes = pfx.expect(TAG_INTEGER)?;
    let version = read_small_int(version_bytes);
    if version != 3 {
        return Err(PfxError::BadVersion(version));
    }

    // authSafe ContentInfo { contentType=id-data, content=[0] EXPLICIT OCTET STRING }
    let auth_safe_body = pfx.expect(TAG_SEQUENCE)?;
    let auth_safe_data = expect_id_data_explicit_octet(auth_safe_body)?;

    // The OCTET STRING content IS the AuthenticatedSafe = SEQUENCE OF ContentInfo.
    let mut auth_safe = Reader::new(auth_safe_data);
    let inner_seq_body = auth_safe.expect(TAG_SEQUENCE)?;
    let mut content_infos = Reader::new(inner_seq_body);

    let mut param_d: Option<Vec<u8>> = None;
    let mut certs: Vec<Vec<u8>> = Vec::new();

    while !content_infos.at_end() {
        let ci_body = content_infos.expect(TAG_SEQUENCE)?;
        let safe_contents = expect_id_data_explicit_octet(ci_body)?;
        // Encrypted-data ContentInfo (id-encryptedData) is *not* used by
        // any test fixture we have today — the AuthenticatedSafe entries
        // we see all use plain id-data with the encryption pushed down
        // into the per-bag PBES2. If that changes we add a branch here.

        // SafeContents := SEQUENCE OF SafeBag
        let mut sc = Reader::new(safe_contents);
        let bags_body = sc.expect(TAG_SEQUENCE)?;
        let mut bags = Reader::new(bags_body);
        while !bags.at_end() {
            let bag_body = bags.expect(TAG_SEQUENCE)?;
            let mut bag = Reader::new(bag_body);
            let bag_id = bag.expect(TAG_OID)?;
            // bagValue is wrapped in [0] EXPLICIT.
            let bag_value = bag.expect(0xA0)?;
            // bagAttributes (SET) is optional — skip whatever is left.

            if bag_id == OID_SHROUDED_KEY_BAG {
                if param_d.is_some() {
                    // Multiple key bags — first one wins. Production
                    // PRRO containers carry a single signing key.
                    continue;
                }
                // The decrypted PKCS#8 holds the private key: wiped on drop.
                let plain = zeroize::Zeroizing::new(decrypt_pbes2(bag_value, password)?);
                let d = der::extract_param_d(&plain).map_err(|_| PfxError::BadPassword)?;
                param_d = Some(d);
            } else if bag_id == OID_CERT_BAG {
                if let Some(cert_der) = extract_cert_from_certbag(bag_value) {
                    certs.push(cert_der);
                }
            }
            // Other bag types (secretBag, etc.) — ignore.
        }
    }

    let param_d = param_d.ok_or(PfxError::NoKeyBag)?;
    Ok(PfxParsed {
        param_d: zeroize::Zeroizing::new(param_d),
        certs,
    })
}

// ─── PBES2 decryption ──────────────────────────────────────────────────────

/// Decrypt a `pkcs-12-pkcs8ShroudedKeyBag` value: PBES2 envelope with
/// PBKDF2-HMAC-GOST34311 + GOST 28147 CFB.
fn decrypt_pbes2(bag_value: &[u8], password: &[u8]) -> Result<Vec<u8>, PfxError> {
    // EncryptedPrivateKeyInfo ::= SEQUENCE {
    //     encryptionAlgorithm AlgorithmIdentifier { OID PBES2, params PBES2-params },
    //     encryptedData       OCTET STRING
    // }
    let mut r = Reader::new(bag_value);
    let epki_body = r.expect(TAG_SEQUENCE)?;
    let mut epki = Reader::new(epki_body);

    let alg_body = epki.expect(TAG_SEQUENCE)?;
    let mut alg = Reader::new(alg_body);
    let alg_oid = alg.expect(TAG_OID)?;
    if alg_oid != OID_PBES2 {
        return Err(PfxError::Pbes2(format!(
            "encryption algorithm OID is not PBES2 (got {} bytes)",
            alg_oid.len()
        )));
    }

    // PBES2-params SEQUENCE { keyDerivationFunc, encryptionScheme }
    let pbes2_params_body = alg.expect(TAG_SEQUENCE)?;
    let mut pbes2_params = Reader::new(pbes2_params_body);

    // keyDerivationFunc SEQUENCE { algorithm OID = PBKDF2, parameters PBKDF2-params }
    let kdf_body = pbes2_params.expect(TAG_SEQUENCE)?;
    let mut kdf = Reader::new(kdf_body);
    let kdf_oid = kdf.expect(TAG_OID)?;
    if kdf_oid != OID_PBKDF2 {
        return Err(PfxError::Pbes2("KDF is not PBKDF2".into()));
    }
    let kdf_params_body = kdf.expect(TAG_SEQUENCE)?;
    let mut kdf_params = Reader::new(kdf_params_body);
    let salt = kdf_params.expect(TAG_OCTET_STRING)?;
    let iters_bytes = kdf_params.expect(TAG_INTEGER)?;
    let iters = read_small_int(iters_bytes);
    // DoS cap. A hostile PFX can set `iters = 1_000_000_000` and the
    // decrypter would run a billion GOST-34.311 hashes on the caller's
    // thread. Real Ukrainian tooling uses 2048-10000 — we cap well
    // above that to stay compatible with rare high-iteration variants
    // while rejecting clearly pathological values.
    const MAX_PBKDF2_ITERS: i64 = 200_000;
    if iters <= 0 || iters > MAX_PBKDF2_ITERS {
        return Err(PfxError::Pbes2(format!(
            "PBKDF2 iter count {iters} outside accepted range (1..{MAX_PBKDF2_ITERS})"
        )));
    }
    // Optional `keyLength` INTEGER + optional `prf` AlgorithmIdentifier.
    // The GOST path does not need them for its single-block 32-byte derived
    // key; the DSTU 7624 path reads them (`kdf_params` is handed over).

    // encryptionScheme SEQUENCE { algorithm OID, parameters SEQUENCE { iv, dke } }
    let enc_body = pbes2_params.expect(TAG_SEQUENCE)?;
    let mut enc = Reader::new(enc_body);
    let enc_oid = enc.expect(TAG_OID)?;
    if enc_oid == OID_DSTU7624_CBC_256 {
        let encrypted = epki.expect(TAG_OCTET_STRING)?;
        return decrypt_dstu7624_cbc_256(kdf_params, enc, salt, iters as u32, encrypted, password);
    }
    // Validate encryption-scheme OID: must be GOST 28147 CFB
    // (1.2.804.2.1.1.1.1.1.1.3). Accepting an unknown OID would
    // silently attempt GOST-CFB decrypt on non-GOST ciphertext.
    const GOST28147_CFB_OID: &[u8] = &[
        0x2A, 0x86, 0x24, 0x02, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x03,
    ];
    if enc_oid != GOST28147_CFB_OID {
        return Err(unsupported("cipher", enc_oid));
    }
    let enc_params_body = enc.expect(TAG_SEQUENCE)?;
    let mut enc_params = Reader::new(enc_params_body);
    let iv = enc_params.expect(TAG_OCTET_STRING)?;
    let dke = enc_params.expect(TAG_OCTET_STRING)?;

    if salt.len() != 32 || iv.len() != 8 || dke.len() != 64 {
        return Err(PfxError::BadParamSizes {
            salt: salt.len(),
            iv: iv.len(),
            sbox: dke.len(),
        });
    }

    let encrypted = epki.expect(TAG_OCTET_STRING)?;
    // Derive session key + decrypt via the any-length CFB path — the
    // encrypted payload is not guaranteed block-aligned. The previous
    // code decrypted only `(len / 8) * 8` bytes and zero-filled the
    // tail, which both (a) produced wrong plaintext for non-aligned
    // payloads and (b) silently normalised tampered tail bytes to
    // zeros instead of surfacing an error. `gost28147_cfb_decrypt_any_len`
    // handles partial trailing blocks correctly (matching jkurwa's
    // `decrypt_cfb` with `Math.ceil(len/8)` blocks).
    let key = pbkdf2_hmac_gost34311(password, salt, iters as u32);
    let iv_arr: [u8; 8] = iv.try_into().expect("iv length checked above");
    let dke_arr: [u8; 64] = dke.try_into().expect("dke length checked above");

    let plain = gost28147_cfb_decrypt_any_len(&key, &iv_arr, &dke_arr, encrypted);
    Ok(plain)
}

/// The PBES2 variant of newer UAPKI-made containers: PBKDF2 with the
/// DSTU 7564 KMAC-256 PRF, then DSTU 7624 (Kalyna) 256/256 in CBC mode with
/// PKCS#7 padding — UAPKI `cm-pkcs12/src/crypto/pkcs5.c::pbes2_crypt`.
///
/// `kdf_rest` is the PBKDF2-params reader positioned after the iteration
/// count; `enc` the encryption-scheme reader positioned after its OID.
fn decrypt_dstu7624_cbc_256(
    mut kdf_rest: Reader<'_>,
    mut enc: Reader<'_>,
    salt: &[u8],
    iters: u32,
    encrypted: &[u8],
    password: &[u8],
) -> Result<Vec<u8>, PfxError> {
    // PBKDF2-params tail: keyLength INTEGER OPTIONAL, prf AlgorithmIdentifier
    // DEFAULT hmacWithSHA1 — in that order.
    let mut prf: Option<&[u8]> = None;
    while !kdf_rest.at_end() {
        let (tag, body) = kdf_rest.read_tlv()?;
        match tag {
            TAG_INTEGER if prf.is_none() => {
                // No keyLength means the cipher's key size; a stated one must be it.
                let len = read_small_int(body);
                if len != kalyna::KEY_LEN as i64 {
                    return Err(PfxError::Pbes2(format!(
                        "PBKDF2 keyLength {len} does not match the DSTU 7624 256-bit key"
                    )));
                }
            }
            TAG_SEQUENCE if prf.is_none() => {
                let mut alg = Reader::new(body);
                let oid = alg.expect(TAG_OID)?;
                // Parameters: absent or NULL, nothing else.
                if !alg.at_end() && (!alg.expect(TAG_NULL)?.is_empty() || !alg.at_end()) {
                    return Err(PfxError::Pbes2("PBKDF2 PRF carries parameters".into()));
                }
                prf = Some(oid);
            }
            _ => {
                return Err(PfxError::Pbes2(
                    "unexpected field in the PBKDF2 parameters".into(),
                ))
            }
        }
    }
    match prf {
        Some(oid) if oid == OID_DSTU7564_KMAC_256 => {}
        Some(oid) => return Err(unsupported("key-derivation", oid)),
        None => return Err(unsupported("key-derivation", OID_HMAC_SHA1)),
    }

    // Parameters: SEQUENCE { iv OCTET STRING } — UAPKI refuses an S-box here.
    let params_body = enc.expect(TAG_SEQUENCE)?;
    let mut params = Reader::new(params_body);
    let iv = params.expect(TAG_OCTET_STRING)?;
    if !params.at_end() || !enc.at_end() {
        return Err(PfxError::Pbes2(
            "DSTU 7624 parameters carry more than an IV".into(),
        ));
    }
    let iv: &[u8; kalyna::BLOCK_LEN] = iv.try_into().map_err(|_| PfxError::BadParamSizes {
        salt: salt.len(),
        iv: iv.len(),
        sbox: 0,
    })?;
    if encrypted.is_empty() || !encrypted.len().is_multiple_of(kalyna::BLOCK_LEN) {
        return Err(PfxError::Pbes2(format!(
            "DSTU 7624 ciphertext of {} bytes is not whole 32-byte blocks",
            encrypted.len()
        )));
    }

    let key = pbkdf2_kmac_kupyna256(password, salt, iters);
    let padded = kalyna::kalyna256_cbc_decrypt(&key, iv, encrypted)
        .ok_or_else(|| PfxError::Pbes2("DSTU 7624 ciphertext length".into()))?;
    let der_len = der_prefix_len(&padded).ok_or(PfxError::BadPassword)?;
    if !is_block_padding(&padded[der_len..]) {
        // A wrong password leaves noise here.
        return Err(PfxError::BadPassword);
    }
    Ok(padded[..der_len].to_vec())
}

/// Length of the DER element (the PrivateKeyInfo SEQUENCE) at the start of `buf`.
fn der_prefix_len(buf: &[u8]) -> Option<usize> {
    let mut r = Reader::new(buf);
    r.expect(TAG_SEQUENCE).ok()?;
    Some(r.pos)
}

/// The bytes after the PrivateKeyInfo must be one whole padding of 1..=32 bytes,
/// in either of the two forms producers write:
/// - ISO/IEC 7816-4 — `0x80` then zeros. The operator's real container
///   (`opens_the_dstu7624_container_from_the_environment`) carries this; it was
///   established by decrypting it, not from a document.
/// - PKCS#7 — every byte the pad length. What UAPKI's writer emits
///   (`make_pkcs7_padding(data, 32)` in `pkcs5.c::pbes2_crypt`). UAPKI's own
///   reader strips `last byte` bytes without checking, and a final 0x00 strips
///   nothing, which is how it reads the 7816-4 containers too.
fn is_block_padding(tail: &[u8]) -> bool {
    let n = tail.len();
    if n == 0 || n > kalyna::BLOCK_LEN {
        return false;
    }
    let iso_7816_4 = tail[0] == 0x80 && tail[1..].iter().all(|&b| b == 0);
    let pkcs7 = tail.iter().all(|&b| b as usize == n);
    iso_7816_4 || pkcs7
}

// ─── ASN.1 helpers ─────────────────────────────────────────────────────────

/// Walk `SEQUENCE { OID id-data, [0] EXPLICIT OCTET STRING data }` and
/// return the OCTET STRING value bytes. Used at every level where PKCS#12
/// wraps a SafeContents inside a ContentInfo with `id-data`.
fn expect_id_data_explicit_octet(body: &[u8]) -> Result<&[u8], PfxError> {
    let mut r = Reader::new(body);
    let oid = r.expect(TAG_OID)?;
    if oid != OID_PKCS7_DATA {
        return Err(PfxError::Pbes2(
            "expected ContentInfo with id-data OID".into(),
        ));
    }
    let explicit_body = r.expect(0xA0)?; // [0] EXPLICIT
    let mut e = Reader::new(explicit_body);
    let octets = e.expect(TAG_OCTET_STRING)?;
    Ok(octets)
}

/// Extract the X.509 cert DER from a `certBag` value: SEQUENCE of
/// `SEQUENCE { id OID, certValue [0] EXPLICIT OCTET STRING }`.
fn extract_cert_from_certbag(bag_value: &[u8]) -> Option<Vec<u8>> {
    // CertBag ::= SEQUENCE { certId OID, certValue [0] EXPLICIT ... }
    // We expect certId = 1.2.840.113549.1.9.22.1 (x509Certificate).
    // Silently accepting any OID would import a non-X.509 blob as if
    // it were a cert — harmless structurally but misleading for the
    // chain consumers downstream.
    const X509_CERT_OID: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x09, 0x16, 0x01];
    let mut r = Reader::new(bag_value);
    let body = r.expect(TAG_SEQUENCE).ok()?;
    let mut s = Reader::new(body);
    let cert_type_oid = s.expect(TAG_OID).ok()?;
    if cert_type_oid != X509_CERT_OID {
        return None; // not an X.509 certBag — skip silently
    }
    let exp_body = s.expect(0xA0).ok()?; // [0] EXPLICIT
    let mut e = Reader::new(exp_body);
    let cert = e.expect(TAG_OCTET_STRING).ok()?;
    Some(cert.to_vec())
}

/// Read a small INTEGER (≤ i64 worth) from its DER content bytes.
/// Two's-complement big-endian. Used for PFX `version` and PBKDF2 `iters`.
fn read_small_int(bytes: &[u8]) -> i64 {
    if bytes.is_empty() {
        return 0;
    }
    let mut v: i64 = (bytes[0] as i8) as i64;
    for &b in &bytes[1..] {
        v = (v << 8) | (b as i64);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// End-to-end parse of the legal-entity ZS2. Cross-validation lives
    /// in `tests/test_pfx_key6_cross.rs` (sanity that PFX-extracted
    /// `param_d` equals the Key-6-extracted one for the same private key).
    #[test]
    fn parse_real_legal_entity_zs2() {
        let Some(password) = crate::interop::prro::fixture_password() else {
            return;
        };
        let path = "/mnt/d/PRRO_GATE/39197544_U250703163535.ZS2";
        let data = match std::fs::read(path) {
            Ok(d) => d,
            Err(_) => {
                eprintln!("SKIP: {} not available", path);
                return;
            }
        };
        let parsed = parse(&data, password.as_bytes()).expect("must parse");
        assert!(
            parsed.param_d.len() >= 32 && parsed.param_d.len() <= 34,
            "param_d length {} unexpected for DSTU_PB_257",
            parsed.param_d.len()
        );
        eprintln!(
            "ZS2 legal-entity param_d ({} bytes): {:02x?}",
            parsed.param_d.len(),
            parsed.param_d
        );
    }

    #[test]
    fn parse_real_director_zs2() {
        let Some(password) = crate::interop::prro::fixture_password() else {
            return;
        };
        let path = "/mnt/d/PRRO_GATE/39197544_2790008754_DU250703163535.ZS2";
        let data = match std::fs::read(path) {
            Ok(d) => d,
            Err(_) => return,
        };
        let parsed = parse(&data, password.as_bytes()).expect("director ZS2 must parse");
        eprintln!(
            "ZS2 director param_d ({} bytes): {:02x?}",
            parsed.param_d.len(),
            parsed.param_d
        );
    }

    // ── DSTU 7624 (Kalyna) CBC + KMAC-PBKDF2 bags ───────────────────────────────────────

    fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        let n = content.len();
        if n < 0x80 {
            out.push(n as u8);
        } else if n < 0x100 {
            out.extend_from_slice(&[0x81, n as u8]);
        } else {
            out.extend_from_slice(&[0x82, (n >> 8) as u8, n as u8]);
        }
        out.extend_from_slice(content);
        out
    }

    fn seq(parts: &[Vec<u8>]) -> Vec<u8> {
        tlv(TAG_SEQUENCE, &parts.concat())
    }

    /// An EncryptedPrivateKeyInfo in the shape of the UAPKI bags (PBES2, PBKDF2
    /// with an optional keyLength and PRF, then the encryption scheme + IV).
    fn epki(
        salt: &[u8],
        iters: u16,
        key_len: Option<u8>,
        prf: Option<&[u8]>,
        enc_oid: &[u8],
        iv: &[u8],
        ct: &[u8],
    ) -> Vec<u8> {
        let mut kdf = vec![
            tlv(TAG_OCTET_STRING, salt),
            tlv(TAG_INTEGER, &iters.to_be_bytes()),
        ];
        if let Some(k) = key_len {
            kdf.push(tlv(TAG_INTEGER, &[k]));
        }
        if let Some(oid) = prf {
            kdf.push(seq(&[tlv(TAG_OID, oid), tlv(TAG_NULL, &[])]));
        }
        let pbes2 = seq(&[
            seq(&[tlv(TAG_OID, OID_PBKDF2), seq(&kdf)]),
            seq(&[tlv(TAG_OID, enc_oid), seq(&[tlv(TAG_OCTET_STRING, iv)])]),
        ]);
        seq(&[
            seq(&[tlv(TAG_OID, OID_PBES2), pbes2]),
            tlv(TAG_OCTET_STRING, ct),
        ])
    }

    /// Kalyna-256 CBC with PKCS#7 padding (as UAPKI writes a bag) or, with
    /// `iso`, ISO/IEC 7816-4 padding (as the operator's real container has).
    fn kalyna_cbc_encrypt_padded(
        key: &[u8; 32],
        iv: &[u8; 32],
        plain: &[u8],
        iso: bool,
    ) -> Vec<u8> {
        let cipher = kalyna::Kalyna256::new(key);
        let pad = 32 - plain.len() % 32;
        let mut data = plain.to_vec();
        if iso {
            data.push(0x80);
            data.extend(std::iter::repeat_n(0, pad - 1));
        } else {
            data.extend(std::iter::repeat_n(pad as u8, pad));
        }
        let mut prev = *iv;
        let mut out = Vec::new();
        for chunk in data.chunks(32) {
            let mut block = [0u8; 32];
            for i in 0..32 {
                block[i] = chunk[i] ^ prev[i];
            }
            prev = cipher.encrypt_block(&block);
            out.extend_from_slice(&prev);
        }
        out
    }

    #[test]
    fn a_dstu7624_bag_decrypts_and_a_wrong_password_is_bad_password() {
        let salt = [0x11u8; 32];
        let iv = [0x22u8; 32];
        // A DstuPrivkey-shaped plaintext (version, curve SEQUENCE, param_d).
        let plain = seq(&[
            tlv(TAG_INTEGER, &[0]),
            seq(&[tlv(TAG_INTEGER, &[1])]),
            tlv(TAG_OCTET_STRING, &[0x5Au8; 32]),
        ]);
        let key = pbkdf2_kmac_kupyna256(b"secret", &salt, 7);
        let ct = kalyna_cbc_encrypt_padded(&key, &iv, &plain, false);

        for (key_len, iso) in [(None, false), (Some(32), false), (None, true)] {
            let ct = kalyna_cbc_encrypt_padded(&key, &iv, &plain, iso);
            let bag = epki(
                &salt,
                7,
                key_len,
                Some(OID_DSTU7564_KMAC_256),
                OID_DSTU7624_CBC_256,
                &iv,
                &ct,
            );
            assert_eq!(decrypt_pbes2(&bag, b"secret").unwrap(), plain);
            assert!(matches!(
                decrypt_pbes2(&bag, b"Secret"),
                Err(PfxError::BadPassword)
            ));
        }
        // The plaintext with a whole extra block of padding, or a padding that
        // is neither form, is not accepted.
        assert!(!is_block_padding(&[]));
        assert!(!is_block_padding(&[0u8; 33]));
        assert!(!is_block_padding(&[0x80, 0, 1]));
        assert!(!is_block_padding(&[3, 3]));
        assert!(!is_block_padding(&[0]));
        assert!(is_block_padding(&[0x80]) && is_block_padding(&[1]));
        assert!(is_block_padding(&[2, 2]) && is_block_padding(&[0x80, 0, 0]));
        // A keyLength other than the cipher's key size is refused.
        let bag = epki(
            &salt,
            7,
            Some(16),
            Some(OID_DSTU7564_KMAC_256),
            OID_DSTU7624_CBC_256,
            &iv,
            &ct,
        );
        assert!(matches!(
            decrypt_pbes2(&bag, b"secret"),
            Err(PfxError::Pbes2(_))
        ));
        // A truncated IV is a size error, not a panic.
        let bag = epki(
            &salt,
            7,
            None,
            Some(OID_DSTU7564_KMAC_256),
            OID_DSTU7624_CBC_256,
            &iv[..16],
            &ct,
        );
        assert!(matches!(
            decrypt_pbes2(&bag, b"secret"),
            Err(PfxError::BadParamSizes { iv: 16, .. })
        ));
    }

    #[test]
    fn an_unsupported_cipher_or_prf_is_an_operator_sentence_carrying_the_oid() {
        let sentence =
            "the key container is encrypted with an algorithm this gateway does not support";
        /// (PRF OID, cipher OID, expected end of the sentence).
        type Case<'a> = (Option<&'a [u8]>, &'a [u8], &'a str);
        let cases: [Case; 3] = [
            // DSTU 7624 CBC-512 (1.2.804.2.1.1.1.1.1.3.5.3): not this build's variant.
            (
                Some(OID_DSTU7564_KMAC_256),
                &[
                    0x2A, 0x86, 0x24, 0x02, 0x01, 0x01, 0x01, 0x01, 0x01, 0x03, 0x05, 0x03,
                ],
                "(cipher OID 1.2.804.2.1.1.1.1.1.3.5.3)",
            ),
            // Kalyna with the HMAC-GOST34311 PRF (1.2.804.2.1.1.1.1.1.2).
            (
                Some(&[0x2A, 0x86, 0x24, 0x02, 0x01, 0x01, 0x01, 0x01, 0x01, 0x02]),
                OID_DSTU7624_CBC_256,
                "(key-derivation OID 1.2.804.2.1.1.1.1.1.2)",
            ),
            // Kalyna with no PRF named: PBKDF2's default, HMAC-SHA1.
            (
                None,
                OID_DSTU7624_CBC_256,
                "(key-derivation OID 1.2.840.113549.2.7)",
            ),
        ];
        for (prf, enc_oid, tail) in cases {
            let bag = epki(&[0u8; 32], 1, None, prf, enc_oid, &[0u8; 32], &[0u8; 32]);
            let err = decrypt_pbes2(&bag, b"x").unwrap_err();
            let shown = err.to_string();
            assert!(matches!(err, PfxError::UnsupportedAlgorithm(_)), "{err:?}");
            assert!(
                shown.starts_with(sentence) && shown.ends_with(tail),
                "{shown}"
            );
        }
    }

    /// The shrouded-key-bag values of a PFX, in order (test-only walk).
    fn key_bag_values(data: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut outer = Reader::new(data);
        let mut pfx = Reader::new(outer.expect(TAG_SEQUENCE).unwrap());
        pfx.expect(TAG_INTEGER).unwrap();
        let auth = expect_id_data_explicit_octet(pfx.expect(TAG_SEQUENCE).unwrap()).unwrap();
        let mut auth = Reader::new(auth);
        let mut cis = Reader::new(auth.expect(TAG_SEQUENCE).unwrap());
        while !cis.at_end() {
            let sc = expect_id_data_explicit_octet(cis.expect(TAG_SEQUENCE).unwrap()).unwrap();
            let mut sc = Reader::new(sc);
            let mut bags = Reader::new(sc.expect(TAG_SEQUENCE).unwrap());
            while !bags.at_end() {
                let mut bag = Reader::new(bags.expect(TAG_SEQUENCE).unwrap());
                let id = bag.expect(TAG_OID).unwrap();
                let value = bag.expect(0xA0).unwrap();
                if id == OID_SHROUDED_KEY_BAG {
                    out.push(value.to_vec());
                }
            }
        }
        out
    }

    /// End-to-end on a real DSTU 7624-encrypted container (operator-supplied,
    /// never in the repository): `PRRO_TEST_KALYNA_KEY_PATH` names the file and
    /// `PRRO_TEST_KALYNA_KEY_PASSWORD` its password; skipped when either is
    /// unset. Prints structural facts and public identifiers only.
    #[test]
    fn opens_the_dstu7624_container_from_the_environment() {
        let (Some(path), Some(password)) = (
            std::env::var("PRRO_TEST_KALYNA_KEY_PATH")
                .ok()
                .filter(|p| !p.is_empty()),
            std::env::var("PRRO_TEST_KALYNA_KEY_PASSWORD")
                .ok()
                .filter(|p| !p.is_empty()),
        ) else {
            eprintln!("SKIP: PRRO_TEST_KALYNA_KEY_PATH / _PASSWORD not set");
            return;
        };
        let data = std::fs::read(&path).expect("read the container");

        /// DSTU 4145 (little-endian, `1.2.804.2.1.1.1.1.3.1.1`).
        const OID_DSTU4145_LE: &[u8] = &[
            0x2A, 0x86, 0x24, 0x02, 0x01, 0x01, 0x01, 0x01, 0x03, 0x01, 0x01,
        ];
        let bags = key_bag_values(&data);
        assert!(!bags.is_empty());
        for (i, bag) in bags.iter().enumerate() {
            let plain = zeroize::Zeroizing::new(decrypt_pbes2(bag, password.as_bytes()).unwrap());
            // PrivateKeyInfo ::= SEQUENCE { version, AlgorithmIdentifier,
            //   privateKey OCTET STRING, attributes [0] OPTIONAL } — and nothing after.
            let mut whole = Reader::new(&plain);
            let mut pki = Reader::new(whole.expect(TAG_SEQUENCE).unwrap());
            assert!(whole.at_end(), "bag {i}: bytes after the PrivateKeyInfo");
            assert_eq!(pki.expect(TAG_INTEGER).unwrap(), &[0], "bag {i}: version");
            let alg_body = pki.expect(TAG_SEQUENCE).unwrap();
            let mut alg = Reader::new(alg_body);
            let alg_oid = alg.expect(TAG_OID).unwrap();
            assert_eq!(alg_oid, OID_DSTU4145_LE, "bag {i}: not a DSTU 4145 key");
            let mut params = Reader::new(alg.expect(TAG_SEQUENCE).unwrap());
            let (curve_tag, curve) = params.read_tlv().unwrap();
            let curve = if curve_tag == TAG_OID {
                crate::cms::envelope::format_oid_dotted(curve)
            } else {
                format!("explicit (tag {curve_tag:#04x})")
            };
            let d = pki.expect(TAG_OCTET_STRING).unwrap();
            // The public key `Q = −d·G` (compressed) for `d` read little-endian,
            // when `d` fits PB-257's 32 bytes — compared with what the
            // attributes carry, it proves the whole decryption chain.
            let public = (d.len() >= 32 && d[32..].iter().all(|b| *b == 0)).then(|| {
                use crate::core::{
                    curve::Curve, field::FieldEl, point::compress_point, point::Point,
                };
                let curve = Curve::dstu_pb_257();
                let s = FieldEl::from_le_bytes(&d[..32], curve.mod_words);
                let g = Point::new(curve.base_x.clone(), curve.base_y.clone());
                compress_point(&g.mul(&s, &curve).negate(), &curve)
            });
            let mut attr_facts = Vec::new();
            if !pki.at_end() {
                let mut attrs = Reader::new(pki.expect(0xA0).unwrap());
                while !attrs.at_end() {
                    let mut attr = Reader::new(attrs.expect(TAG_SEQUENCE).unwrap());
                    let oid =
                        crate::cms::envelope::format_oid_dotted(attr.expect(TAG_OID).unwrap());
                    let values = attr.read_tlv().unwrap().1;
                    let holds_q = public
                        .as_ref()
                        .is_some_and(|q| values.windows(q.len()).any(|w| w == q.as_slice()));
                    attr_facts.push(format!(
                        "{oid} ({} bytes, holds Q(d LE): {holds_q})",
                        values.len()
                    ));
                }
            }
            assert!(pki.at_end(), "bag {i}: trailing fields");
            assert_eq!(der::extract_param_d(&plain).unwrap().len(), d.len());
            eprintln!(
                "bag {i}: bag {} bytes, PKCS#8 valid: yes, {} bytes, alg {}, curve {curve}, \
                 param_d {} bytes (bytes above 31 zero: {}), attributes {attr_facts:?}",
                bag.len(),
                plain.len(),
                crate::cms::envelope::format_oid_dotted(alg_oid),
                d.len(),
                d.len() >= 32 && d[32..].iter().all(|b| *b == 0)
            );
        }
        let extracted = crate::interop::prro::containers::extract_private_key(&data, &password)
            .expect("the DSTU 7624 container must open");
        assert_eq!(
            extracted.format,
            crate::interop::prro::containers::ContainerFormat::Pfx
        );
        eprintln!(
            "extract_private_key: ok, param_d {} bytes, certs {}",
            extracted.param_d.len(),
            extracted.certs.len()
        );
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let candidates = extracted
            .subject_key_id_candidates()
            .expect("a non-degenerate key");
        for ski in &candidates {
            eprintln!("SKI candidate (public): {}", hex(ski));
        }
        // The container names its key by the Kupyna-256 identifier (the bags'
        // `localKeyId`), which is also the CA's SubjectKeyIdentifier: it must be
        // one of the candidates — this proves byte order and sign end to end.
        let local_key_id: [u8; 32] = data
            .windows(2 + 32)
            .find(|w| w[0] == 0x04 && w[1] == 32 && candidates[2..].iter().any(|c| &w[2..] == c))
            .map(|w| w[2..].try_into().unwrap())
            .expect("the container's localKeyId is one of the Kupyna-256 candidates");
        eprintln!("localKeyId matches candidate: {}", hex(&local_key_id));
        assert!(matches!(
            parse(&data, b"definitely-not-the-password"),
            Err(PfxError::BadPassword)
        ));
    }

    #[test]
    fn parse_wrong_password_returns_typed_error() {
        let path = "/mnt/d/PRRO_GATE/39197544_U250703163535.ZS2";
        let data = match std::fs::read(path) {
            Ok(d) => d,
            Err(_) => return,
        };
        let r = parse(&data, b"wrongpassword");
        assert!(
            matches!(r, Err(PfxError::BadPassword)),
            "expected BadPassword, got {:?}",
            r
        );
    }
}
