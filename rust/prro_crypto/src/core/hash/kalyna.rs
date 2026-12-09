//! Kalyna (DSTU 7624:2014) block cipher — the 256-bit block / 256-bit key
//! variant only, plus its CBC decryption.
//!
//! This is the cipher of the PKCS#12 PBES2 encryption scheme
//! `1.2.804.2.1.1.1.1.1.3.5.2` (`id-dstu7624cbc-256`: DSTU 7624, CBC mode,
//! 256-bit block, 256-bit key) that newer Ukrainian key containers use for
//! their shrouded key bags. It lives under `hash/` next to GOST 28147 and
//! Kupyna for the same reason GOST 28147 does: Kalyna and Kupyna share the
//! S-boxes and the MDS matrix, and this module reuses Kupyna's combined
//! SubBytes+MixColumns tables (`kupyna_tables::T`, which are UAPKI's
//! `dstu7624.c` tables) for the forward round.
//!
//! Only what the key container needs is implemented: one block size, one key
//! size, encryption (the key schedule needs it) and decryption, CBC decryption.
//! It is not constant-time beyond what the table lookups give — it decrypts a
//! container its owner opens with their own password.
//!
//! ## Source
//!
//! Algorithm: R. Oliynykov et al., "A New Encryption Standard of Ukraine: The
//! Kalyna Block Cipher", IACR ePrint 2015/650, and the authors' reference
//! implementation <https://github.com/Roman-Oliynykov/Kalyna-reference>
//! (`kalyna.c`: round structure, ShiftRows offsets, key schedule; `tables.c`:
//! the inverse MDS matrix). Test vectors: DSTU 7624:2014 examples as carried by
//! that reference (`main.c`) and by Bouncy Castle `DSTU7624Test`.

use super::kupyna::kupyna_tables::T;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// Block length in bytes (256 bits).
pub const BLOCK_LEN: usize = 32;
/// Key length in bytes (256 bits).
pub const KEY_LEN: usize = 32;

/// Columns (64-bit words) in the state.
const NB: usize = 4;
/// 64-bit words in the key.
const NK: usize = 4;
/// Rounds for the 256/256 variant.
const NR: usize = 14;

/// The four DSTU 7624 S-boxes π0..π3. Row `i` of the state goes through
/// π(i mod 4); the combined table `T[i]` holds that S-box in byte `i` (the
/// diagonal of the MDS matrix is 0x01), so it is read back from there rather
/// than transcribed a second time.
const SBOX: [[u8; 256]; 4] = [
    sbox_from_t(0),
    sbox_from_t(1),
    sbox_from_t(2),
    sbox_from_t(3),
];

const INV_SBOX: [[u8; 256]; 4] = [
    invert(&SBOX[0]),
    invert(&SBOX[1]),
    invert(&SBOX[2]),
    invert(&SBOX[3]),
];

/// First row of the inverse MDS matrix (circulant; `tables.c::mds_inv_matrix`).
const MDS_INV_ROW: [u8; 8] = [0xAD, 0x95, 0x76, 0xA8, 0x2F, 0x49, 0xD7, 0xCA];

/// GF(2^8) reduction polynomial x^8 + x^4 + x^3 + x^2 + 1.
const REDUCTION: u8 = 0x1D;

const fn sbox_from_t(row: usize) -> [u8; 256] {
    let mut s = [0u8; 256];
    let mut x = 0;
    while x < 256 {
        s[x] = (T[row][x] >> (8 * row)) as u8;
        x += 1;
    }
    s
}

const fn invert(s: &[u8; 256]) -> [u8; 256] {
    let mut inv = [0u8; 256];
    let mut x = 0;
    while x < 256 {
        inv[s[x] as usize] = x as u8;
        x += 1;
    }
    inv
}

fn gf_mul(mut x: u8, mut y: u8) -> u8 {
    let mut r = 0u8;
    while y != 0 {
        if y & 1 == 1 {
            r ^= x;
        }
        let high = x & 0x80;
        x <<= 1;
        if high != 0 {
            x ^= REDUCTION;
        }
        y >>= 1;
    }
    r
}

#[inline]
fn byte(word: u64, row: usize) -> usize {
    ((word >> (8 * row)) & 0xFF) as usize
}

/// One encryption round without the key: SubBytes, ShiftRows (row `i` moves
/// `i / 2` columns for a 4-column state), MixColumns — via the combined tables.
fn encipher_round(s: &[u64; NB]) -> [u64; NB] {
    let mut out = [0u64; NB];
    for j in 0..NB {
        let mut w = 0u64;
        for i in 0..8 {
            w ^= T[i][byte(s[(j + NB - i / 2) % NB], i)];
        }
        out[j] = w;
    }
    out
}

/// The inverse of [`encipher_round`]: InvMixColumns, InvShiftRows, InvSubBytes.
fn decipher_round(s: &[u64; NB]) -> [u64; NB] {
    // InvMixColumns, column by column.
    let mut mixed = [0u64; NB];
    for j in 0..NB {
        let mut w = 0u64;
        for r in 0..8 {
            let mut acc = 0u8;
            for b in 0..8 {
                acc ^= gf_mul(MDS_INV_ROW[(b + 8 - r) % 8], byte(s[j], b) as u8);
            }
            w |= (acc as u64) << (8 * r);
        }
        mixed[j] = w;
    }
    // InvShiftRows + InvSubBytes.
    let mut out = [0u64; NB];
    for j in 0..NB {
        let mut w = 0u64;
        for i in 0..8 {
            let v = byte(mixed[(j + i / 2) % NB], i);
            w |= (INV_SBOX[i % 4][v] as u64) << (8 * i);
        }
        out[j] = w;
    }
    out
}

fn add(s: &mut [u64; NB], k: &[u64; NB]) {
    for j in 0..NB {
        s[j] = s[j].wrapping_add(k[j]);
    }
}

fn sub(s: &mut [u64; NB], k: &[u64; NB]) {
    for j in 0..NB {
        s[j] = s[j].wrapping_sub(k[j]);
    }
}

fn xor(s: &mut [u64; NB], k: &[u64; NB]) {
    for j in 0..NB {
        s[j] ^= k[j];
    }
}

fn load(bytes: &[u8; BLOCK_LEN]) -> [u64; NB] {
    let mut w = [0u64; NB];
    for j in 0..NB {
        let mut b = [0u8; 8];
        b.copy_from_slice(&bytes[8 * j..8 * j + 8]);
        w[j] = u64::from_le_bytes(b);
    }
    w
}

fn store(w: &[u64; NB]) -> [u8; BLOCK_LEN] {
    let mut out = [0u8; BLOCK_LEN];
    for j in 0..NB {
        out[8 * j..8 * j + 8].copy_from_slice(&w[j].to_le_bytes());
    }
    out
}

/// Kalyna-256/256 with its expanded key schedule. Round keys are wiped on drop.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct Kalyna256 {
    round_keys: [[u64; NB]; NR + 1],
}

impl Kalyna256 {
    /// Expand `key` (32 bytes) into the 15 round keys (`KalynaKeyExpand`).
    pub fn new(key: &[u8; KEY_LEN]) -> Self {
        let mut k = Zeroizing::new(load(key));
        let mut cipher = Kalyna256 {
            round_keys: [[0u64; NB]; NR + 1],
        };

        // K_sigma ("kt"): three keyed rounds over the constant (Nb + Nk + 1).
        let mut kt = Zeroizing::new([0u64; NB]);
        kt[0] = (NB + NK + 1) as u64;
        add(&mut kt, &k);
        *kt = encipher_round(&kt);
        xor(&mut kt, &k);
        *kt = encipher_round(&kt);
        add(&mut kt, &k);
        *kt = encipher_round(&kt);

        // Even round keys.
        let mut tmv = [0x0001_0001_0001_0001u64; NB];
        let mut round = 0;
        loop {
            let mut kt_round = Zeroizing::new(*kt);
            add(&mut kt_round, &tmv);

            let mut s = Zeroizing::new(*k);
            add(&mut s, &kt_round);
            *s = encipher_round(&s);
            xor(&mut s, &kt_round);
            *s = encipher_round(&s);
            add(&mut s, &kt_round);
            cipher.round_keys[round] = *s;

            if round == NR {
                break;
            }
            round += 2;
            for w in tmv.iter_mut() {
                *w <<= 1;
            }
            k.rotate_left(1);
        }

        // Odd round keys: the previous even key rotated left by 2*Nb + 3 bytes.
        for i in (1..NR).step_by(2) {
            let mut bytes = Zeroizing::new(store(&cipher.round_keys[i - 1]));
            bytes.rotate_left(2 * NB + 3);
            cipher.round_keys[i] = load(&bytes);
        }
        cipher
    }

    /// Encrypt one block (`KalynaEncipher`).
    pub fn encrypt_block(&self, block: &[u8; BLOCK_LEN]) -> [u8; BLOCK_LEN] {
        let mut s = Zeroizing::new(load(block));
        add(&mut s, &self.round_keys[0]);
        for round in 1..NR {
            *s = encipher_round(&s);
            xor(&mut s, &self.round_keys[round]);
        }
        *s = encipher_round(&s);
        add(&mut s, &self.round_keys[NR]);
        store(&s)
    }

    /// Decrypt one block (`KalynaDecipher`).
    pub fn decrypt_block(&self, block: &[u8; BLOCK_LEN]) -> [u8; BLOCK_LEN] {
        let mut s = Zeroizing::new(load(block));
        sub(&mut s, &self.round_keys[NR]);
        for round in (1..NR).rev() {
            *s = decipher_round(&s);
            xor(&mut s, &self.round_keys[round]);
        }
        *s = decipher_round(&s);
        sub(&mut s, &self.round_keys[0]);
        store(&s)
    }
}

/// CBC decryption with Kalyna-256/256: `P_i = D(C_i) ⊕ C_{i-1}`, `C_0 = iv`.
///
/// No padding is removed — the caller knows its padding rule. `None` when the
/// ciphertext is empty or not a whole number of 32-byte blocks.
pub fn kalyna256_cbc_decrypt(
    key: &[u8; KEY_LEN],
    iv: &[u8; BLOCK_LEN],
    ciphertext: &[u8],
) -> Option<Zeroizing<Vec<u8>>> {
    if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(BLOCK_LEN) {
        return None;
    }
    let cipher = Kalyna256::new(key);
    let mut out = Zeroizing::new(Vec::with_capacity(ciphertext.len()));
    let mut prev = *iv;
    for chunk in ciphertext.chunks_exact(BLOCK_LEN) {
        let mut block = [0u8; BLOCK_LEN];
        block.copy_from_slice(chunk);
        let mut plain = Zeroizing::new(cipher.decrypt_block(&block));
        for (p, c) in plain.iter_mut().zip(prev.iter()) {
            *p ^= c;
        }
        out.extend_from_slice(&plain[..]);
        prev = block;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    fn arr(hex: &str) -> [u8; 32] {
        h(hex).try_into().unwrap()
    }

    /// 00 01 02 … 1F.
    fn ascending(from: u8) -> [u8; 32] {
        std::array::from_fn(|i| from + i as u8)
    }

    /// 1F 1E … 00 (and the like): `from`, `from - 1`, ….
    fn descending(from: u8) -> [u8; 32] {
        std::array::from_fn(|i| from - i as u8)
    }

    /// DSTU 7624:2014 encryption example, 256-bit block / 256-bit key
    /// (reference `main.c` `pt44_e`/`key44_e`/`expect44_e`; Bouncy Castle
    /// `DSTU7624Test` vector 2).
    #[test]
    fn ecb_256_256_encrypt_standard_vector() {
        let c = Kalyna256::new(&ascending(0x00));
        assert_eq!(
            c.encrypt_block(&ascending(0x20)),
            arr("F66E3D570EC92135AEDAE323DCBD2A8CA03963EC206A0D5A88385C24617FD92C")
        );
    }

    /// DSTU 7624:2014 decryption example, 256/256 (reference `main.c`
    /// `ct44_d`/`key44_d`/`expect44_d`): key 1F…00, ciphertext 3F…20.
    #[test]
    fn ecb_256_256_decrypt_standard_vector() {
        let c = Kalyna256::new(&descending(0x1F));
        assert_eq!(
            c.decrypt_block(&descending(0x3F)),
            arr("7FC5237896674E8603C1E9B03F8B4BA3AB5B7C592C3FC3D361EDD12586B20FE3")
        );
    }

    #[test]
    fn decrypt_inverts_encrypt() {
        let c = Kalyna256::new(&arr(
            "5A90F2372E1216D2F1C32278EEF24F9230343A3715ABE0CBF7A0AC84D1445838",
        ));
        for seed in [0u8, 0x5A, 0xFF] {
            let pt: [u8; 32] = std::array::from_fn(|i| seed ^ (i as u8).wrapping_mul(37));
            assert_eq!(c.decrypt_block(&c.encrypt_block(&pt)), pt);
        }
    }

    /// DSTU 7624:2014 CBC example, 256/256 (Bouncy Castle `DSTU7624Test`
    /// vector 9): key 00…1F, IV 20…3F, plaintext 40…9F (three blocks).
    /// Decrypting the published ciphertext must give the published plaintext.
    #[test]
    fn cbc_256_256_standard_vector_decrypts() {
        let ct = h(
            "9CDFDAA75929E7C2A5CFC1BF16B42C5AE3886D0258E8C577DC01DAF62D185FB9\
                    99B9867736B87110F5F1BC7481912C593F48FF79E2AFDFAB9F704A277EC3E557\
                    B1B0A9F223DAE6ED5AF591C4F2D6FB22E48334F5E9B96B1A2EA5200F30A406CE",
        );
        let expected: Vec<u8> = (0x40u8..=0x9F).collect();
        let pt = kalyna256_cbc_decrypt(&ascending(0x00), &ascending(0x20), &ct).unwrap();
        assert_eq!(&pt[..], &expected[..]);
    }

    #[test]
    fn cbc_refuses_partial_or_empty_input() {
        let k = ascending(0);
        assert!(kalyna256_cbc_decrypt(&k, &k, &[]).is_none());
        assert!(kalyna256_cbc_decrypt(&k, &k, &[0u8; 31]).is_none());
        assert!(kalyna256_cbc_decrypt(&k, &k, &[0u8; 33]).is_none());
        assert!(kalyna256_cbc_decrypt(&k, &k, &[0u8; 64]).is_some());
    }

    /// The S-boxes read back from the combined tables are the DSTU 7624 ones:
    /// π0 equals the standalone Kupyna S-box table, every one is a permutation,
    /// and tables `T[i]` and `T[i + 4]` carry the same S-box.
    #[test]
    fn sboxes_from_the_combined_tables_are_consistent() {
        assert_eq!(SBOX[0], super::super::kupyna::kupyna_tables::SBOX);
        for i in 0..4 {
            assert_eq!(SBOX[i], sbox_from_t(i + 4), "T[{i}] vs T[{}]", i + 4);
            let mut seen = [false; 256];
            for &v in &SBOX[i] {
                seen[v as usize] = true;
            }
            assert!(seen.iter().all(|s| *s), "pi{i} is not a permutation");
            for x in 0..256 {
                assert_eq!(INV_SBOX[i][SBOX[i][x] as usize] as usize, x);
            }
        }
    }
}
