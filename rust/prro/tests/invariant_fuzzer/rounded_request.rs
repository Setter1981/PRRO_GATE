//! Cash rounding — the request of a cashier: what it asks for, how one is made up, and how it goes
//! on the wire. Shared by the main fuzzer and the link lanes (each names this file). What the
//! gateway must make of it is not here: the main fuzzer's model keeps its own legs and refusals,
//! the oracle P15 (`cash_line`) its own arithmetic.

use serde_json::json;

use crate::cash_line::Asked;

/// One good of `goods_kop` (tax group 1), the client's `rounding_kop` (signed; `0` — none). It is
/// paid `goods + rounding + over_kop` in all (`over_kop`: change to give): the first `card_kop` by
/// card, `split_kop` as a cash leg of its own, the rest in one cash leg, the largest, which the
/// rounding is of — unless `wrong` says otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoundedReceipt {
    pub is_return: bool,
    pub goods_kop: i64,
    pub rounding_kop: i64,
    pub over_kop: i64,
    pub split_kop: i64,
    pub card_kop: i64,
    pub wrong: Option<WrongRounding>,
}

/// A wrong rounding request — each is wrong in this one way, everything else fits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrongRounding {
    /// More than 50 kopecks.
    TooLarge,
    /// Paid by card alone.
    WithoutCash,
    /// A sale's card pays more than its goods, 10 kopecks of cash beside it.
    CardAboveGoods,
    /// Rounded down to nothing — or nothing left to pay in cash beside the card (10 kopecks of
    /// cash handed over).
    TotalNotPositive,
    /// What the largest cash leg is left to pay is not whole tens of kopecks — while, beside
    /// another payment, the whole receipt may be.
    NotTenKopecks,
    /// A rounding on service cash-in.
    NotSupported,
}

impl WrongRounding {
    /// The refusal the ingress contract names for it.
    pub fn code(self) -> &'static str {
        match self {
            WrongRounding::TooLarge => "CASH_ROUNDING_TOO_LARGE",
            WrongRounding::WithoutCash => "CASH_ROUNDING_WITHOUT_CASH",
            WrongRounding::CardAboveGoods => "CHANGE_EXCEEDS_CASH",
            WrongRounding::TotalNotPositive => "CASH_ROUNDING_TOTAL_NOT_POSITIVE",
            WrongRounding::NotTenKopecks => "CASH_ROUNDING_NOT_TEN_KOPECKS",
            WrongRounding::NotSupported => "CASH_ROUNDING_NOT_SUPPORTED",
        }
    }
}

// ─── making one up ────────────────────────────────────────────────────────────────

/// Numbers read off one hash: a splitmix64 stream, so a step's amounts do not repeat its choice.
pub struct Bits(u64);

impl Bits {
    /// The stream of step `i` of the case whose steps read `case`.
    pub fn of(salt: &str, case: &str, i: usize) -> Self {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in salt.bytes().chain(case.bytes()).chain(i.to_le_bytes()) {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        Self(h)
    }

    /// A number of `0..n`.
    pub fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % n
    }

    /// A number of `lo..=hi`.
    fn kop(&mut self, lo: i64, hi: i64) -> i64 {
        lo + i64::try_from(self.below(u64::try_from(hi - lo + 1).expect("ordered"))).expect("fits")
    }
}

/// The National Bank's first lawful rule: to 10 kopecks, an ending of 1–4 down, of 5–9 up. (The
/// gateway demands neither rule.)
fn ten_rounding(goods_kop: i64) -> i64 {
    match goods_kop % 10 {
        0 => 0,
        tail @ 1..=4 => -tail,
        tail => 10 - tail,
    }
}

/// The second lawful rule: the National Bank's table to 50 kopecks.
fn table_rounding(goods_kop: i64) -> i64 {
    let tail = goods_kop % 100;
    match tail {
        1..=24 => -tail,
        25..=74 => 50 - tail,
        75..=99 => 100 - tail,
        _ => 0,
    }
}

/// Which lawful rule a rounding is, for the reach counters: `ten`, `fifty`, `either` (they agree)
/// or `neither`.
pub fn rounding_rule(goods_kop: i64, rounding_kop: i64) -> &'static str {
    match (
        ten_rounding(goods_kop) == rounding_kop,
        table_rounding(goods_kop) == rounding_kop,
    ) {
        (true, true) => "either",
        (true, false) => "ten",
        (false, true) => "fifty",
        (false, false) => "neither",
    }
}

/// A rounding by one of the two lawful rules, each as often.
fn lawful_rounding(goods_kop: i64, bits: &mut Bits) -> i64 {
    if bits.below(2) == 0 {
        ten_rounding(goods_kop)
    } else {
        table_rounding(goods_kop)
    }
}

/// Another rounding the gateway takes: whole tens to pay, at most 50 kopecks, of neither rule.
fn unlawful_rounding(goods_kop: i64, bits: &mut Bits) -> i64 {
    let down = -(goods_kop % 10);
    let all: Vec<i64> = (-5..=5)
        .map(|k| down + 10 * k)
        .filter(|r| *r != 0 && r.abs() <= 50 && goods_kop + r > 0)
        .filter(|r| rounding_rule(goods_kop, *r) == "neither")
        .collect();
    all[usize::try_from(bits.below(all.len() as u64)).expect("small")]
}

/// A sale of a kopeck total, paid in cash, one in four of them partly by card, one in six in two
/// cash legs (either of any number of kopecks): mostly rounded — what the largest cash leg pays, by
/// one of the two lawful rules, now and then by neither —, one in five not at all; one in four with
/// change.
pub fn sale(bits: &mut Bits) -> RoundedReceipt {
    let goods_kop = bits.kop(125, 20_124);
    let card_kop = if bits.below(4) == 0 {
        bits.kop(1, goods_kop * 2 / 3)
    } else {
        0
    };
    let in_cash = goods_kop - card_kop;
    // The smaller leg, however the other is rounded.
    let split_kop = if in_cash >= 300 && bits.below(6) == 0 {
        bits.kop(1, in_cash / 3)
    } else {
        0
    };
    let base = in_cash - split_kop;
    let rounding_kop = match bits.below(10) {
        0..=1 => 0,
        2..=3 => unlawful_rounding(base, bits),
        _ => lawful_rounding(base, bits),
    };
    let over_kop = if bits.below(4) == 0 {
        bits.kop(1, (base + rounding_kop).clamp(2, 5_000) / 2)
    } else {
        0
    };
    RoundedReceipt {
        is_return: false,
        goods_kop,
        rounding_kop,
        over_kop,
        split_kop,
        card_kop,
        wrong: None,
    }
}

/// The return of `of` (or, with none, of a sale nobody saw): the whole of it, with its rounding
/// and its legs, or a part in one sum of cash, rounded by a lawful rule.
pub fn return_of(of: Option<RoundedReceipt>, bits: &mut Bits) -> RoundedReceipt {
    let of = of.unwrap_or_else(|| sale(bits));
    if of.goods_kop < 200 || bits.below(2) == 0 {
        return RoundedReceipt {
            is_return: true,
            over_kop: 0,
            ..of
        };
    }
    let part = bits.kop(75, of.goods_kop - 1);
    RoundedReceipt {
        is_return: true,
        goods_kop: part,
        rounding_kop: lawful_rounding(part, bits),
        over_kop: 0,
        split_kop: 0,
        card_kop: 0,
        wrong: None,
    }
}

/// A wrong request, each of the six ways alike (the two that can be wrong beside another payment —
/// one in two of them so).
pub fn wrong(bits: &mut Bits) -> RoundedReceipt {
    let wrong = [
        WrongRounding::TooLarge,
        WrongRounding::WithoutCash,
        WrongRounding::CardAboveGoods,
        WrongRounding::TotalNotPositive,
        WrongRounding::NotTenKopecks,
        WrongRounding::NotSupported,
    ][usize::try_from(bits.below(6)).expect("small")];
    if wrong == WrongRounding::CardAboveGoods || bits.below(2) == 0 {
        let goods_kop = bits.kop(20, 200) * 100 + bits.kop(1, 9) + 10 * bits.kop(0, 9);
        let beside = RoundedReceipt {
            is_return: bits.below(3) == 0,
            goods_kop,
            rounding_kop: 10,
            over_kop: 0,
            split_kop: 0,
            card_kop: goods_kop,
            wrong: Some(wrong),
        };
        match wrong {
            WrongRounding::CardAboveGoods => {
                return RoundedReceipt {
                    is_return: false,
                    card_kop: goods_kop + bits.kop(11, 500),
                    ..beside
                }
            }
            // The card pays all the goods; the rounding up is all there would be to pay in cash.
            WrongRounding::TotalNotPositive => return beside,
            // The whole total rounded to tens, the largest cash leg not: beside a card or beside
            // another cash leg.
            WrongRounding::NotTenKopecks => {
                let other = 10 * bits.kop(1, 59) + bits.kop(1, 9);
                let by_card = bits.below(2) == 0;
                return RoundedReceipt {
                    rounding_kop: unlawful_rounding(goods_kop, bits),
                    card_kop: if by_card { other } else { 0 },
                    split_kop: if by_card { 0 } else { other },
                    ..beside
                };
            }
            _ => {}
        }
    }
    let goods_kop = match wrong {
        WrongRounding::TotalNotPositive => bits.kop(1, 50),
        _ => bits.kop(20, 200) * 100 + bits.kop(1, 9) + 10 * bits.kop(0, 9),
    };
    let rounding_kop = match wrong {
        WrongRounding::TooLarge => {
            let down = -(goods_kop % 10);
            if bits.below(2) == 0 {
                down - 50
            } else {
                down + 60
            }
        }
        WrongRounding::TotalNotPositive => -goods_kop,
        // One kopeck off a right one; off a rounding of one kopeck that is none at all: take two.
        WrongRounding::NotTenKopecks => match unlawful_rounding(goods_kop, bits) {
            1 | -1 => 2,
            up @ 2.. => up - 1,
            down => down + 1,
        },
        _ => unlawful_rounding(goods_kop, bits),
    };
    RoundedReceipt {
        is_return: wrong != WrongRounding::NotSupported && bits.below(3) == 0,
        goods_kop,
        rounding_kop,
        over_kop: 0,
        split_kop: 0,
        card_kop: 0,
        wrong: Some(wrong),
    }
}

// ─── on the wire ──────────────────────────────────────────────────────────────────

impl RoundedReceipt {
    /// The command and the payload of the request; `say_zero`: a rounding of zero is written out
    /// rather than left out (the same request).
    pub fn wire(&self, say_zero: bool) -> (&'static str, serde_json::Value) {
        let to_pay = self.goods_kop + self.rounding_kop;
        let leg = |kind: &str, kop: i64| json!({"type": kind, "amount_kopecks": kop});
        // (by card, a cash leg of its own, the largest cash leg)
        let rest = to_pay + self.over_kop - self.split_kop - self.card_kop;
        let (card, split, cash) = match self.wrong {
            Some(WrongRounding::WithoutCash) => (to_pay, 0, 0),
            Some(WrongRounding::TotalNotPositive | WrongRounding::CardAboveGoods) => {
                (self.card_kop, 0, 10)
            }
            _ => (self.card_kop, self.split_kop, rest),
        };
        let payments: Vec<_> = [("CASHLESS_1", card), ("CASH", split), ("CASH", cash)]
            .into_iter()
            .filter(|(_, kop)| *kop != 0)
            .map(|(kind, kop)| leg(kind, kop))
            .collect();
        let service = self.wrong == Some(WrongRounding::NotSupported);
        let (command, direction, sale, ret) = match (service, self.is_return) {
            (true, _) => ("SERVICE_IN", "SALE", self.goods_kop, 0),
            (false, true) => ("RETURN", "RETURN", 0, self.goods_kop),
            (false, false) => ("SELL", "SALE", self.goods_kop, 0),
        };
        let goods = json!([{
            "name": "Rounded item", "quantity_milli": 1000, "price_kopecks": self.goods_kop,
            "tax_group_1": 1, "tax_group_2": 0, "article_code": 1,
        }]);
        let mut payload = json!({
            "direction": direction,
            "goods": if service { json!([]) } else { goods },
            "payments": if service { json!([]) } else { json!(payments) },
            "totals": {"sale_kopecks": sale, "return_kopecks": ret},
        });
        if self.rounding_kop != 0 || say_zero {
            payload["cash_rounding_kopecks"] = json!(self.rounding_kop);
        }
        (command, payload)
    }

    /// The request as the oracle P15 knows it (a valid one).
    pub fn asked(&self) -> Asked {
        Asked {
            is_return: self.is_return,
            goods: self.goods_kop,
            rounding: self.rounding_kop,
            paid: self.goods_kop + self.rounding_kop + self.over_kop,
        }
    }

    /// What a valid one's rounding is of: the goods less the card and the smaller cash leg.
    pub fn base(&self) -> i64 {
        self.goods_kop - self.card_kop - self.split_kop
    }

    /// The same receipt with another rounding, one the gateway takes, for the same money when it
    /// covers it — so that nothing but the rounding need differ.
    pub fn otherwise(&self) -> RoundedReceipt {
        let base = self.base();
        let tail = base % 10;
        let rounding_kop = if self.rounding_kop == 0 && tail != 0 {
            // It was not rounded: to the ten below.
            vec![-tail]
        } else {
            vec![self.rounding_kop - 10, self.rounding_kop + 10]
        }
        .into_iter()
        .find(|k| k.abs() <= 50 && base + k > 0)
        .expect("one of the two is a rounding the gateway takes");
        let over = self.rounding_kop + self.over_kop - rounding_kop;
        RoundedReceipt {
            rounding_kop,
            over_kop: if self.is_return { 0 } else { over.max(0) },
            ..*self
        }
    }
}
