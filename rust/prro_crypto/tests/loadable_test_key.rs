//! The loadable test key: `tests/fixtures/test_key40a0.pfx` + `tests/fixtures/test_key40a0.cer`.
//!
//! Until now the repository had the test key `Key40A0` only as a raw scalar, so no test could
//! open a key the way the gateway does (a password-protected container file, and the
//! certificate in a `.cer` beside it) — every test of a command that loads a cashier's key
//! stopped before the key. These two files close that gap. They are public test material,
//! bound to no real CA or person; the password is `password`.
//!
//! Both are BUILT, by the recipe below, from files already in this directory (all from the
//! jkurwa upstream test corpus, BSD):
//!
//! * `test_key40a0.pfx` — a PKCS#12 holding ONE shrouded key bag: jkurwa's PBES2 store of
//!   `Key40A0` (`jkurwa_STORE_A040.p8` — upstream `test/data/STORE_A040.dat`, renamed because `*.dat` is reserved for real keys in `.gitignore`: PBKDF2-HMAC-GOST34311, 10 000 iterations, GOST 28147 CFB),
//!   re-encrypted under the SAME parameters (salt, iterations, IV, S-box, algorithm
//!   identifier bytes verbatim) after one change to the cleartext: jkurwa writes the scalar
//!   in 36 bytes (nine 32-bit words, the top four bytes zero) while key containers from the
//!   Ukrainian CAs write 32 (or 33) and the gateway accepts only those — so the four zero
//!   bytes are dropped. The recipe first checks that decrypting it gives
//!   exactly `Key40A0.cer` (the cleartext key), which pins our decryption against jkurwa's.
//!   No certificate bag; no MAC (the gateway's PFX reader does not require one).
//! * `test_key40a0.cer` — `SELF_SIGNED1.cer` (another key's signing certificate, KeyUsage
//!   digitalSignature) with its 33 public-key bytes replaced by `Key40A0`'s and its `notAfter`
//!   moved from 2023-11-14 to 2049-12-31 (the signing session refuses a certificate whose end
//!   date cannot be read, and a test must not depend on the calendar). Its CA signature no
//!   longer verifies — the gateway does not verify the issuer's signature on a cashier's
//!   certificate; it checks that the certificate is THIS key's.
//!
//! [`the_committed_files_are_exactly_what_the_recipe_builds`] pins the provenance: change a
//! byte of either file and it fails. To rebuild them (only if the recipe changes):
//! `PRRO_MINT_TEST_KEY=1 cargo test -p prro_crypto --test loadable_test_key`.

use prro_crypto::cms::envelope::{extract_cert_pubkey_bytes, parse_cert_basic_fields};
use prro_crypto::core::hash::gost28147::Gost;
use prro_crypto::core::point::compress_point;
use prro_crypto::interop::prro::containers::{
    detect_format, extract_private_key, ContainerError, ContainerFormat, ExtractedKey,
};
use prro_crypto::interop::prro::der::extract_param_d;
use prro_crypto::interop::prro::pbe::{gost28147_cfb_decrypt_any_len, pbkdf2_hmac_gost34311};
use prro_crypto::{Curve, FieldEl, Point};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/");
const STORE_A040: &[u8] = include_bytes!("fixtures/jkurwa_STORE_A040.p8");
const RAW_KEY40A0: &[u8] = include_bytes!("fixtures/Key40A0.cer");
const SELF_SIGNED1: &[u8] = include_bytes!("fixtures/SELF_SIGNED1.cer");
const PASSWORD: &str = "password";

// DER tags and OIDs (contents only).
const SEQUENCE: u8 = 0x30;
const INTEGER: u8 = 0x02;
const OCTET_STRING: u8 = 0x04;
const OID: u8 = 0x06;
const CONTEXT_0: u8 = 0xA0;
/// 1.2.840.113549.1.7.1 id-data
const OID_DATA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x01];
/// 1.2.840.113549.1.12.10.1.2 pkcs-12-pkcs8ShroudedKeyBag
const OID_SHROUDED_KEY_BAG: &[u8] = &[
    0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x0C, 0x0A, 0x01, 0x02,
];
/// notAfter of `SELF_SIGNED1.cer` (UTCTime 231114221320Z) and its replacement (491231235959Z).
const NOT_AFTER_2023: &[u8] = b"\x17\x0d231114221320Z";
const NOT_AFTER_2049: &[u8] = b"\x17\x0d491231235959Z";

fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let n = content.len();
    if n < 0x80 {
        out.push(u8::try_from(n).unwrap());
    } else if n < 0x100 {
        out.extend_from_slice(&[0x81, u8::try_from(n).unwrap()]);
    } else {
        let n = u16::try_from(n).expect("fixture below 64 KiB");
        out.push(0x82);
        out.extend_from_slice(&n.to_be_bytes());
    }
    out.extend_from_slice(content);
    out
}

fn seq(parts: &[Vec<u8>]) -> Vec<u8> {
    tlv(SEQUENCE, &parts.concat())
}

/// ContentInfo { id-data, [0] EXPLICIT OCTET STRING { content } }
fn data_content_info(content: &[u8]) -> Vec<u8> {
    seq(&[
        tlv(OID, OID_DATA),
        tlv(CONTEXT_0, &tlv(OCTET_STRING, content)),
    ])
}

/// The PFX: version 3, an AuthenticatedSafe with one SafeContents holding one shrouded key
/// bag whose value is `epki`.
fn build_pfx(epki: &[u8]) -> Vec<u8> {
    let bag = seq(&[tlv(OID, OID_SHROUDED_KEY_BAG), tlv(CONTEXT_0, epki)]);
    let safe_contents = seq(&[bag]);
    let authenticated_safe = seq(&[data_content_info(&safe_contents)]);
    seq(&[
        tlv(INTEGER, &[0x03]),
        data_content_info(&authenticated_safe),
    ])
}

/// The pieces of the jkurwa store (offsets as `openssl asn1parse` prints them; each one
/// checked against its tag and length before use).
struct Store {
    /// The whole encryptionAlgorithm AlgorithmIdentifier TLV (PBES2 + its parameters).
    algorithm: &'static [u8],
    salt: &'static [u8],
    iterations: u32,
    iv: [u8; 8],
    sbox: [u8; 64],
    ciphertext: &'static [u8],
}

fn store() -> Store {
    let s = STORE_A040;
    assert_eq!(s.len(), 436);
    assert_eq!(&s[4..7], &[SEQUENCE, 0x81, 176], "AlgorithmIdentifier");
    assert_eq!(&s[36..38], &[OCTET_STRING, 32], "salt");
    assert_eq!(&s[70..72], &[INTEGER, 2], "iterations");
    assert_eq!(&s[107..109], &[OCTET_STRING, 8], "IV");
    assert_eq!(&s[117..119], &[OCTET_STRING, 64], "S-box");
    assert_eq!(&s[183..186], &[OCTET_STRING, 0x81, 250], "encryptedData");
    Store {
        algorithm: &s[4..183],
        salt: &s[38..70],
        iterations: u32::from(u16::from_be_bytes([s[72], s[73]])),
        iv: s[109..117].try_into().unwrap(),
        sbox: s[119..183].try_into().unwrap(),
        ciphertext: &s[186..436],
    }
}

/// GOST 28147 CFB encryption of a stream of any length (the inverse of
/// `gost28147_cfb_decrypt_any_len`: the feedback is the ciphertext block).
fn cfb_encrypt(key: &[u8; 32], iv: &[u8; 8], sbox: &[u8; 64], clear: &[u8]) -> Vec<u8> {
    let mut cipher = Gost::with_packed_sbox(sbox);
    cipher.set_key(key);
    let mut out = Vec::with_capacity(clear.len());
    let mut feedback = *iv;
    let mut gamma = [0u8; 8];
    for block in clear.chunks(8) {
        cipher.encrypt64(&feedback, &mut gamma);
        let start = out.len();
        out.extend(block.iter().zip(gamma).map(|(p, g)| p ^ g));
        if block.len() == 8 {
            feedback.copy_from_slice(&out[start..]);
        }
    }
    out
}

/// `Key40A0.cer` (a PrivateKeyInfo) with its 36-byte privateKey OCTET STRING cut to 32
/// bytes; everything else verbatim.
fn key40a0_with_a_32_byte_scalar() -> Vec<u8> {
    let k = RAW_KEY40A0;
    assert_eq!(k.len(), 250);
    assert_eq!(&k[..3], &[SEQUENCE, 0x81, 247]);
    assert_eq!(&k[210..212], &[OCTET_STRING, 36], "privateKey");
    assert_eq!(&k[244..248], &[0, 0, 0, 0], "only zero bytes are dropped");
    assert_eq!(&k[248..], &[CONTEXT_0, 0], "empty attributes");
    tlv(
        SEQUENCE,
        &[&k[3..210], &tlv(OCTET_STRING, &k[212..244])[..], &k[248..]].concat(),
    )
}

/// The EncryptedPrivateKeyInfo of the test key.
fn build_epki() -> Vec<u8> {
    let st = store();
    let key = pbkdf2_hmac_gost34311(PASSWORD.as_bytes(), st.salt, st.iterations);
    // Our decryption reproduces jkurwa's store exactly.
    assert_eq!(
        gost28147_cfb_decrypt_any_len(&key, &st.iv, &st.sbox, st.ciphertext),
        RAW_KEY40A0,
        "the jkurwa store decrypts to Key40A0.cer"
    );
    let clear = key40a0_with_a_32_byte_scalar();
    let ciphertext = cfb_encrypt(&key, &st.iv, &st.sbox, &clear);
    seq(&[st.algorithm.to_vec(), tlv(OCTET_STRING, &ciphertext)])
}

/// `Key40A0`'s scalar, 32 little-endian bytes.
fn key40a0_scalar() -> [u8; 32] {
    let raw = extract_param_d(RAW_KEY40A0).expect("raw fixture scalar");
    assert!(
        raw.len() >= 32 && raw[32..].iter().all(|b| *b == 0),
        "unexpected raw fixture scalar width"
    );
    let mut d = [0u8; 32];
    d.copy_from_slice(&raw[..32]);
    d
}

/// The public key the textbook way (`Q = −d·G`), compressed — independent of the
/// production key-identifier code.
fn public_key_of(d: &[u8; 32]) -> Vec<u8> {
    let curve = Curve::dstu_pb_257();
    let d = FieldEl::from_le_bytes(d, curve.mod_words);
    let g = Point::new(curve.base_x.clone(), curve.base_y.clone());
    compress_point(&g.mul(&d, &curve).negate(), &curve)
}

fn replace_once(haystack: &mut [u8], from: &[u8], to: &[u8]) {
    assert_eq!(from.len(), to.len());
    let hits: Vec<usize> = haystack
        .windows(from.len())
        .enumerate()
        .filter(|(_, w)| *w == from)
        .map(|(i, _)| i)
        .collect();
    assert_eq!(hits.len(), 1, "the bytes to replace occur exactly once");
    haystack[hits[0]..hits[0] + to.len()].copy_from_slice(to);
}

fn build_certificate(d: &[u8; 32]) -> Vec<u8> {
    let mut cert = SELF_SIGNED1.to_vec();
    let theirs = extract_cert_pubkey_bytes(&cert).expect("fixture certificate public key");
    let ours = public_key_of(d);
    assert_ne!(theirs, ours, "SELF_SIGNED1 is another key's certificate");
    replace_once(&mut cert, &theirs, &ours);
    replace_once(&mut cert, NOT_AFTER_2023, NOT_AFTER_2049);
    cert
}

fn committed(name: &str) -> Vec<u8> {
    std::fs::read(format!("{FIXTURES}{name}")).unwrap_or_else(|e| panic!("read {name}: {e}"))
}

fn open_test_key() -> ExtractedKey {
    extract_private_key(&committed("test_key40a0.pfx"), PASSWORD)
        .expect("the test key opens with its password")
}

#[test]
fn the_committed_files_are_exactly_what_the_recipe_builds() {
    let pfx = build_pfx(&build_epki());
    let cer = build_certificate(&key40a0_scalar());
    if std::env::var_os("PRRO_MINT_TEST_KEY").is_some() {
        std::fs::write(format!("{FIXTURES}test_key40a0.pfx"), &pfx).unwrap();
        std::fs::write(format!("{FIXTURES}test_key40a0.cer"), &cer).unwrap();
    }
    assert_eq!(
        committed("test_key40a0.pfx"),
        pfx,
        "test_key40a0.pfx drifted"
    );
    assert_eq!(
        committed("test_key40a0.cer"),
        cer,
        "test_key40a0.cer drifted"
    );
}

#[test]
fn the_test_key_opens_with_its_password_into_key40a0() {
    let data = committed("test_key40a0.pfx");
    assert_eq!(detect_format(&data), Some(ContainerFormat::Pfx));
    let key = open_test_key();
    assert_eq!(key.format, ContainerFormat::Pfx);
    assert_eq!(&key.param_d[..], &key40a0_scalar()[..]);
    assert!(
        key.certs.is_empty(),
        "the certificate lives in the .cer beside it"
    );
}

#[test]
fn the_test_key_refuses_a_wrong_password() {
    let err = extract_private_key(&committed("test_key40a0.pfx"), "not-the-password")
        .expect_err("a wrong password must not open the key");
    assert!(
        !matches!(err, ContainerError::UnknownFormat),
        "a wrong password is not an unknown format: {err:?}"
    );
}

#[test]
fn the_test_certificate_is_the_test_keys_signing_certificate_valid_until_2049() {
    let cer = committed("test_key40a0.cer");
    let mut key = open_test_key();
    key.attach_certificate(cer.clone())
        .expect("the certificate is this key's");
    assert_eq!(key.signing_cert(), Some(cer.as_slice()));

    let fields = parse_cert_basic_fields(&cer).expect("certificate fields");
    assert_eq!(fields.valid_to, "2049-12-31T23:59:59Z");
    assert_eq!(fields.valid_from, "2017-07-14T02:40:00Z");

    // …and SELF_SIGNED1 itself is still refused for this key (the substitution is what made
    // it this key's).
    let mut other = open_test_key();
    assert!(matches!(
        other.attach_certificate(SELF_SIGNED1.to_vec()),
        Err(ContainerError::CertificateNotForThisKey)
    ));
}
