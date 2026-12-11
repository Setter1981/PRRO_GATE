//! Field and scalar-multiplication arithmetic at every DSTU 4145-2002
//! polynomial-basis width, checked against an independent slow reference
//! (bd PRRO_GATE-fzx: "PB-431 fast-path point multiplication returns
//! off-curve points").
//!
//! The reference below shares NO code with the crate: its own u64-limb
//! polynomials, schoolbook shift-and-add multiplication with explicit bit-by-
//! bit reduction, the extended Euclidean inverse, and textbook affine
//! double-and-add (Hankerson–Menezes–Vanstone, "Guide to ECC", §3.1.2) with
//! the curve coefficient `a` kept explicit. Every oracle validates itself:
//! the reduction polynomials are proven irreducible by Rabin's test before
//! they are used, and the PB-431 parameters are proven consistent (G on the
//! curve, n·G = O) by the reference before the crate is compared with them.
//!
//! Sources:
//!   - reduction polynomials: DSTU 4145-2002, polynomial-basis table
//!     (m = 163 … 431). Irreducibility is re-checked here, so a mistyped row
//!     fails `dstu_polynomials_are_irreducible` instead of silently testing a
//!     ring with zero divisors.
//!   - DSTU PB-431 curve (A = 1, B, base point, order, cofactor 2, pentanomial
//!     x^431 + x^5 + x^3 + x + 1): jkurwa 1.21.2 `lib/standard.js`
//!     (`DSTU_PB_431`, BSD licence, the same reference the crate's PB-257
//!     constants come from).
//!
//! The crate signs on PB-257 only (`Curve::dstu_pb_257`, A = 0); PB-431 is
//! not a named curve in the crate. These tests build the 431-bit curve from
//! its public parameters because a key on it can arrive in a container next
//! to the PB-257 one, and the generic `Point::mul` must not hand back a wrong
//! point for any curve it accepts.
//!
//! Same file as `prro_crypto/tests/test_curve_widths.rs` (only this crate's
//! name differs): `core/proj.rs` and `core/point.rs` are shared copies, the
//! field arithmetic (`gf2m`, `field`) is this crate's own.

// Explicit index loops mirror the core's style (see core/mod.rs).
#![allow(clippy::needless_range_loop)]

use prro_crypto_v2::{Curve, FieldEl, Point};

// ─── deterministic RNG (fixed seed, no dependency) ──────────────────────────

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }
}

// ─── independent reference: GF(2)[x] on u64 limbs ───────────────────────────

mod reference {
    /// Polynomial over GF(2), little-endian u64 limbs, trimmed (no zero top limb).
    pub type Poly = Vec<u64>;

    pub fn trim(mut p: Poly) -> Poly {
        while p.last() == Some(&0) {
            p.pop();
        }
        p
    }

    pub fn bit(p: &[u64], i: usize) -> bool {
        i / 64 < p.len() && (p[i / 64] >> (i % 64)) & 1 == 1
    }

    pub fn degree(p: &[u64]) -> Option<usize> {
        for w in (0..p.len()).rev() {
            if p[w] != 0 {
                return Some(w * 64 + 63 - p[w].leading_zeros() as usize);
            }
        }
        None
    }

    pub fn add(a: &[u64], b: &[u64]) -> Poly {
        let mut out = vec![0u64; a.len().max(b.len())];
        for i in 0..out.len() {
            out[i] = a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
        }
        trim(out)
    }

    /// `acc += v · x^s`.
    pub fn xor_shifted(acc: &mut Poly, v: &[u64], s: usize) {
        let (ws, bs) = (s / 64, s % 64);
        if acc.len() < v.len() + ws + 1 {
            acc.resize(v.len() + ws + 1, 0);
        }
        for (i, &w) in v.iter().enumerate() {
            acc[i + ws] ^= w << bs;
            if bs != 0 {
                acc[i + ws + 1] ^= w >> (64 - bs);
            }
        }
    }

    /// `f = x^m + Σ x^k` for `k` in `low` (`low` includes 0).
    pub fn modulus(m: usize, low: &[usize]) -> Poly {
        let mut f = vec![0u64; m / 64 + 1];
        f[m / 64] |= 1 << (m % 64);
        for &k in low {
            f[k / 64] ^= 1 << (k % 64);
        }
        f
    }

    /// Explicit reduction: clear every bit of degree ≥ m from the top down
    /// by adding `f · x^(d−m)`.
    pub fn reduce(mut v: Poly, f: &[u64], m: usize) -> Poly {
        while let Some(d) = degree(&v) {
            if d < m {
                break;
            }
            xor_shifted(&mut v, f, d - m);
        }
        trim(v)
    }

    /// Schoolbook shift-and-add: `a·b = Σ_{bit i of b} a·x^i`, then reduce.
    pub fn mul(a: &[u64], b: &[u64], f: &[u64], m: usize) -> Poly {
        let mut acc = Poly::new();
        if let Some(db) = degree(b) {
            for i in 0..=db {
                if bit(b, i) {
                    xor_shifted(&mut acc, a, i);
                }
            }
        }
        reduce(acc, f, m)
    }

    /// Extended Euclid (invariants `a·g1 ≡ u`, `a·g2 ≡ v` mod f).
    pub fn inv(a: &[u64], f: &[u64], m: usize) -> Poly {
        let mut u = reduce(a.to_vec(), f, m);
        let mut v = f.to_vec();
        let mut g1: Poly = vec![1];
        let mut g2: Poly = Poly::new();
        loop {
            let du = degree(&u).expect("inverse of zero, or gcd(a, f) != 1");
            if du == 0 {
                break;
            }
            let dv = degree(&v).expect("v is never zero");
            if du < dv {
                std::mem::swap(&mut u, &mut v);
                std::mem::swap(&mut g1, &mut g2);
                continue;
            }
            xor_shifted(&mut u, &v, du - dv);
            xor_shifted(&mut g1, &g2, du - dv);
        }
        reduce(g1, f, m)
    }

    /// Affine point; `None` is the point at infinity.
    pub type Pt = Option<(Poly, Poly)>;

    /// y² + xy = x³ + a·x² + b over GF(2)[x]/f.
    pub struct RefCurve {
        pub m: usize,
        pub f: Poly,
        pub a: Poly,
        pub b: Poly,
    }

    impl RefCurve {
        fn mul(&self, x: &[u64], y: &[u64]) -> Poly {
            mul(x, y, &self.f, self.m)
        }

        pub fn on_curve(&self, p: &Pt) -> bool {
            match p {
                None => true,
                Some((x, y)) => {
                    let lhs = add(&self.mul(y, y), &self.mul(x, y));
                    let x2 = self.mul(x, x);
                    let rhs = add(&add(&self.mul(&x2, x), &self.mul(&self.a, &x2)), &self.b);
                    lhs == rhs
                }
            }
        }

        /// 2P: λ = x + y/x, x3 = λ² + λ + a, y3 = x² + λ·x3 + x3.
        pub fn double(&self, p: &Pt) -> Pt {
            let (x, y) = p.as_ref()?;
            if x.is_empty() {
                return None; // (0, √b) has order 2
            }
            let lam = add(x, &self.mul(y, &inv(x, &self.f, self.m)));
            let x3 = add(&add(&self.mul(&lam, &lam), &lam), &self.a);
            let y3 = add(&add(&self.mul(x, x), &self.mul(&lam, &x3)), &x3);
            Some((x3, y3))
        }

        /// P + Q: λ = (y1 + y2)/(x1 + x2), x3 = λ² + λ + x1 + x2 + a,
        /// y3 = λ·(x1 + x3) + x3 + y1.
        pub fn add(&self, p: &Pt, q: &Pt) -> Pt {
            let (x1, y1) = match p {
                None => return q.clone(),
                Some(v) => v,
            };
            let (x2, y2) = match q {
                None => return p.clone(),
                Some(v) => v,
            };
            if x1 == x2 {
                return if y1 == y2 { self.double(p) } else { None };
            }
            let lam = self.mul(&add(y1, y2), &inv(&add(x1, x2), &self.f, self.m));
            let x3 = add(
                &add(&add(&self.mul(&lam, &lam), &lam), &add(x1, x2)),
                &self.a,
            );
            let y3 = add(&add(&self.mul(&lam, &add(x1, &x3)), &x3), y1);
            Some((x3, y3))
        }

        /// Left-to-right double-and-add over the bits of `k`.
        pub fn scalar_mul(&self, k: &[u64], p: &Pt) -> Pt {
            let mut r: Pt = None;
            if let Some(dk) = degree(k) {
                for i in (0..=dk).rev() {
                    r = self.double(&r);
                    if bit(k, i) {
                        r = self.add(&r, p);
                    }
                }
            }
            r
        }
    }
}

use reference::{Poly, Pt, RefCurve};

// ─── the DSTU 4145-2002 polynomial-basis widths ─────────────────────────────

/// (m, exponents of the non-leading terms of the reduction polynomial).
const DSTU_PB_POLYNOMIALS: &[(usize, &[usize])] = &[
    (163, &[7, 6, 3, 0]),
    (167, &[6, 0]),
    (173, &[10, 2, 1, 0]),
    (179, &[4, 2, 1, 0]),
    (191, &[9, 0]),
    (233, &[9, 4, 1, 0]),
    (257, &[12, 0]),
    (307, &[8, 4, 2, 0]),
    (367, &[21, 0]),
    (431, &[5, 3, 1, 0]),
];

/// The crate's field parameters for width `m`: (p_exp, p_words, mod_words).
fn crate_field(m: usize, low: &[usize]) -> (Vec<u32>, Vec<u32>, usize) {
    let mod_words = m.div_ceil(32);
    let mut p_exp = vec![m as u32];
    p_exp.extend(low.iter().map(|&k| k as u32));
    let mut p_words = vec![0u32; mod_words];
    p_words[m / 32] |= 1 << (m % 32);
    for &k in low {
        p_words[k / 32] ^= 1 << (k % 32);
    }
    (p_exp, p_words, mod_words)
}

fn to_poly(f: &FieldEl) -> Poly {
    let mut out = vec![0u64; f.bytes.len().div_ceil(2)];
    for (i, &w) in f.bytes.iter().enumerate() {
        out[i / 2] |= (w as u64) << (32 * (i % 2));
    }
    reference::trim(out)
}

fn to_pt(p: &Point) -> Pt {
    if p.is_zero() {
        None
    } else {
        Some((to_poly(&p.x), to_poly(&p.y)))
    }
}

/// A uniformly random element of degree < m (crate layout).
fn random_element(rng: &mut SplitMix64, m: usize) -> FieldEl {
    let mod_words = m.div_ceil(32);
    let mut words: Vec<u32> = (0..mod_words).map(|_| rng.next_u32()).collect();
    if !m.is_multiple_of(32) {
        words[mod_words - 1] &= (1u32 << (m % 32)) - 1;
    }
    FieldEl::from_words(words)
}

/// Structured edge elements: 1, x, x^(m−1), all m bits set, the top word
/// only, alternating bits — the shapes a word-boundary or top-word bug hits.
fn edge_elements(m: usize) -> Vec<FieldEl> {
    let mod_words = m.div_ceil(32);
    let mut out = Vec::new();
    let one_bit = |i: usize| {
        let mut w = vec![0u32; mod_words];
        w[i / 32] |= 1 << (i % 32);
        FieldEl::from_words(w)
    };
    out.push(one_bit(0));
    out.push(one_bit(1));
    out.push(one_bit(m - 1));
    out.push(one_bit(32 * (mod_words - 1)));
    let mut all = vec![u32::MAX; mod_words];
    let mut alt = vec![0xAAAA_AAAAu32; mod_words];
    if !m.is_multiple_of(32) {
        all[mod_words - 1] &= (1u32 << (m % 32)) - 1;
        alt[mod_words - 1] &= (1u32 << (m % 32)) - 1;
    }
    out.push(FieldEl::from_words(all));
    out.push(FieldEl::from_words(alt));
    out
}

// ─── (0) the oracles' own inputs are sound ──────────────────────────────────

/// Rabin's test for prime m: f is irreducible iff x^(2^m) ≡ x (mod f) and
/// f has no root in GF(2) (constant term 1, odd number of terms).
#[test]
fn dstu_polynomials_are_irreducible() {
    for &(m, low) in DSTU_PB_POLYNOMIALS {
        assert!(
            (2..m).all(|d| m % d != 0),
            "m = {m} must be prime for this test"
        );
        assert!(low.contains(&0), "m = {m}: constant term missing");
        assert_eq!(
            (1 + low.len()) % 2,
            1,
            "m = {m}: even term count ⇒ x + 1 divides f"
        );
        let f = reference::modulus(m, low);
        let x: Poly = vec![2];
        let mut t = x.clone();
        for _ in 0..m {
            t = reference::mul(&t, &t, &f, m);
        }
        assert_eq!(
            t, x,
            "m = {m}: x^(2^m) != x mod f — the polynomial is reducible"
        );
    }
}

// ─── (e) field identities at every width, crate vs reference ────────────────

#[test]
fn field_arithmetic_matches_reference_at_every_dstu_width() {
    let mut rng = SplitMix64(0x5EED_0431_F2A0_0001);
    for &(m, low) in DSTU_PB_POLYNOMIALS {
        let (p_exp, p_words, mw) = crate_field(m, low);
        let f = reference::modulus(m, low);
        let one = FieldEl::one(mw);

        let mut elems = edge_elements(m);
        for _ in 0..24 {
            elems.push(random_element(&mut rng, m));
        }
        for i in 0..elems.len() {
            let a = &elems[i];
            let b = &elems[(i + 1) % elems.len()];
            let c = &elems[(i + 7) % elems.len()];
            let (ra, rb) = (to_poly(a), to_poly(b));

            let ab = a.mod_mul(b, &p_exp, mw);
            assert_eq!(
                to_poly(&ab),
                reference::mul(&ra, &rb, &f, m),
                "m = {m}: a·b differs from the reference (#{i})"
            );

            let a2 = a.mod_sqr(&p_exp, mw);
            assert_eq!(a2, a.mod_mul(a, &p_exp, mw), "m = {m}: a² != a·a (#{i})");
            assert_eq!(
                to_poly(&a2),
                reference::mul(&ra, &ra, &f, m),
                "m = {m}: a² differs from the reference (#{i})"
            );

            let ab_c = ab.mod_mul(c, &p_exp, mw);
            let a_bc = a.mod_mul(&b.mod_mul(c, &p_exp, mw), &p_exp, mw);
            assert_eq!(ab_c, a_bc, "m = {m}: (a·b)·c != a·(b·c) (#{i})");

            if !a.is_zero() {
                let a_inv = a.invert(&p_exp, &p_words, mw);
                assert_eq!(
                    a.mod_mul(&a_inv, &p_exp, mw),
                    one,
                    "m = {m}: a·a⁻¹ != 1 (#{i})"
                );
                let r_inv = reference::inv(&ra, &f, m);
                assert_eq!(
                    to_poly(&a_inv),
                    r_inv,
                    "m = {m}: a⁻¹ differs from the reference (#{i})"
                );
                assert_eq!(
                    reference::mul(&ra, &r_inv, &f, m),
                    vec![1],
                    "m = {m}: reference inverse is wrong (#{i})"
                );
            }
        }
    }
}

// ─── DSTU PB-431 ────────────────────────────────────────────────────────────

/// DSTU PB-431 from jkurwa 1.21.2 `lib/standard.js` (`DSTU_PB_431`).
fn dstu_pb_431() -> Curve {
    let m: u32 = 431;
    let (p_exp, p_words, mod_words) = crate_field(431, &[5, 3, 1, 0]);
    let hex = |s: &str| FieldEl::from_hex(&s.replace(' ', ""), mod_words);
    Curve {
        m,
        p_exp,
        p_words,
        mod_words,
        a: hex("1"),
        b: hex("03CE 10490F6A 708FC26D FE8C3D27 C4F94E69 0134D5BF F988D8D2 8AAEAEDE 975936C6 6BAC536B 18AE2DC3 12CA4931 17DAA469 C640CAF3"),
        order: hex("3FFF FFFFFFFF FFFFFFFF FFFFFFFF FFFFFFFF FFFFFFFF FFFFFFFF FFBA3175 458009A8 C0A724F0 2F81AA8A 1FCBAF80 D90C7A95 110504CF"),
        kofactor: 2,
        base_x: hex("1A62 BA79D981 33A16BBA E7ED9A8E 03C32E08 24D57AEF 72F88986 874E5AAE 49C27BED 49A2A950 58068426 C2171E99 FD3B43C5 947C857D"),
        base_y: hex("70B5 E1E14031 C1F70BBE FE96BDDE 66F45175 4B4CA5F4 8DA241F3 31AA396B 8D1839A8 55C1769B 1EA14BA5 3308B5E2 723724E0 90E02DB9"),
    }
}

fn ref_curve(c: &Curve) -> RefCurve {
    let m = c.m as usize;
    let low: Vec<usize> = c.p_exp[1..].iter().map(|&k| k as usize).collect();
    RefCurve {
        m,
        f: reference::modulus(m, &low),
        a: to_poly(&c.a),
        b: to_poly(&c.b),
    }
}

fn base(c: &Curve) -> Point {
    Point::new(c.base_x.clone(), c.base_y.clone())
}

/// Oracles (a) and (b) on the reference side: the published parameters are a
/// curve, G is on it, and n·G = O. Proves the transcription before the crate
/// is judged against it.
#[test]
fn pb431_parameters_are_consistent_under_the_reference() {
    let c = dstu_pb_431();
    let rc = ref_curve(&c);
    let g = to_pt(&base(&c));
    assert!(rc.on_curve(&g), "PB-431 G is not on the curve (reference)");
    assert!(
        c.contains(&c.base_x, &c.base_y),
        "PB-431 G is not on the curve (crate)"
    );
    assert_eq!(
        rc.scalar_mul(&to_poly(&c.order), &g),
        None,
        "n·G != O (reference)"
    );
}

/// Oracle (b) on the crate: n·G = O through the public `Point::mul` (the
/// projective wNAF fast path) and through the affine `mul_naive`.
#[test]
fn pb431_order_times_base_is_infinity() {
    let c = dstu_pb_431();
    let g = base(&c);
    assert!(
        g.mul_naive(&c.order, &c).is_zero(),
        "n·G != O via mul_naive"
    );
    let fast = g.mul(&c.order, &c);
    assert!(
        fast.is_zero(),
        "n·G != O via Point::mul (on curve: {})",
        c.contains(&fast.x, &fast.y)
    );
}

/// Oracles (c) and (d): `Point::mul` equals the reference double-and-add on
/// random full-width scalars (fixed seed), and every point it returns is on
/// the curve.
#[test]
fn pb431_fast_path_matches_reference_on_random_scalars() {
    let c = dstu_pb_431();
    let rc = ref_curve(&c);
    let g = base(&c);
    let rg = to_pt(&g);
    let mut rng = SplitMix64(0x5EED_0431_F2A0_0002);
    let mut scalars: Vec<FieldEl> = vec![
        FieldEl::from_words({
            let mut w = vec![0u32; c.mod_words];
            w[0] = 2;
            w
        }),
        c.order.add(&FieldEl::one(c.mod_words)), // n XOR 1 = n − 1 (n is odd): −G
    ];
    for _ in 0..2 {
        scalars.push(random_element(&mut rng, 430));
    }
    for (i, k) in scalars.iter().enumerate() {
        let want = rc.scalar_mul(&to_poly(k), &rg);
        assert!(
            rc.on_curve(&want),
            "reference produced an off-curve point (#{i})"
        );
        let fast = g.mul(k, &c);
        assert!(
            rc.on_curve(&to_pt(&fast)),
            "Point::mul returned an off-curve point (#{i})"
        );
        assert_eq!(to_pt(&fast), want, "Point::mul != reference (#{i})");
    }
}

// ─── the same class of bug at every width, a = 0 and a = 1 ──────────────────

/// For every DSTU width and both values of `a`: a random point P, the curve
/// through it (b := y² + xy + x³ + a·x²), and k·P by `Point::mul`,
/// `Point::mul_naive` and the reference. The group law does not depend on the
/// group order, so no base point or order is needed. Scalars are 64 and 96
/// bits (every doubling and addition formula runs dozens of times; full-width
/// scalars are covered by the PB-431 and PB-257 tests, and keep this one
/// cheap in a debug build).
#[test]
fn scalar_mul_matches_reference_at_every_width_for_a0_and_a1() {
    let mut rng = SplitMix64(0x5EED_0431_F2A0_0003);
    let mut failures = Vec::new();
    for &(m, low) in DSTU_PB_POLYNOMIALS {
        let (p_exp, p_words, mw) = crate_field(m, low);
        for a_val in [0u32, 1] {
            let a = FieldEl::from_words({
                let mut w = vec![0u32; mw];
                w[0] = a_val;
                w
            });
            let x = random_element(&mut rng, m);
            let y = random_element(&mut rng, m);
            // b = y² + xy + x³ + a·x² (crate arithmetic is cross-checked
            // against the reference by `rc.on_curve` just below).
            let x2 = x.mod_sqr(&p_exp, mw);
            let mut b = y.mod_sqr(&p_exp, mw);
            b.add_assign(&x.mod_mul(&y, &p_exp, mw));
            b.add_assign(&x2.mod_mul(&x, &p_exp, mw));
            b.add_assign(&a.mod_mul(&x2, &p_exp, mw));
            assert!(!b.is_zero(), "m = {m}: degenerate b");
            let c = Curve {
                m: m as u32,
                p_exp: p_exp.clone(),
                p_words: p_words.clone(),
                mod_words: mw,
                a,
                b,
                order: FieldEl::zero(mw),
                kofactor: 1,
                base_x: x.clone(),
                base_y: y.clone(),
            };
            let rc = ref_curve(&c);
            let p = Point::new(x, y);
            let rp = to_pt(&p);
            assert!(
                rc.on_curve(&rp),
                "m = {m}, a = {a_val}: test point not on its curve"
            );

            let mut k_words = |n: usize| {
                let mut w = vec![0u32; mw];
                for i in 0..n {
                    w[i] = rng.next_u32();
                }
                w[n - 1] |= 1 << 31;
                FieldEl::from_words(w)
            };
            for (label, k) in [("64-bit", k_words(2)), ("96-bit", k_words(3))] {
                let want = rc.scalar_mul(&to_poly(&k), &rp);
                let naive = p.mul_naive(&k, &c);
                if to_pt(&naive) != want {
                    failures.push(format!(
                        "m = {m}, a = {a_val}, {label}: mul_naive != reference"
                    ));
                }
                let fast = p.mul(&k, &c);
                if to_pt(&fast) != want {
                    failures.push(format!(
                        "m = {m}, a = {a_val}, {label}: Point::mul != reference (on curve: {})",
                        rc.on_curve(&to_pt(&fast))
                    ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} mismatches:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

// ─── PB-257 (production): the fast path against the same reference ─────────

#[test]
fn pb257_fast_path_matches_reference_on_random_scalars() {
    let c = Curve::dstu_pb_257();
    let rc = ref_curve(&c);
    let g = base(&c);
    let rg = to_pt(&g);
    assert!(rc.on_curve(&rg));
    assert_eq!(
        rc.scalar_mul(&to_poly(&c.order), &rg),
        None,
        "PB-257 n·G != O (reference)"
    );
    let mut rng = SplitMix64(0x5EED_0257_F2A0_0004);
    for i in 0..3 {
        let k = random_element(&mut rng, 256);
        let want = rc.scalar_mul(&to_poly(&k), &rg);
        let fast = g.mul(&k, &c);
        assert!(
            rc.on_curve(&to_pt(&fast)),
            "PB-257 Point::mul off-curve (#{i})"
        );
        assert_eq!(to_pt(&fast), want, "PB-257 Point::mul != reference (#{i})");
    }
}
