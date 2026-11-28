//! Fixed-point decimal types: `int64` values with a scale of 1e-9.
//!
//! Canonical tables and the order path never use floating point (`docs/design/03-data.md` §4.1).
//! A value `v` represents `v / 1_000_000_000`. The range is about ±9.22e9 units
//! for prices and quantities, enough for every listed instrument at 9 decimal places.
//!
//! Arithmetic is **checked**: overflow returns `None` and never wraps.

use crate::CoreError;
use std::fmt;
use std::str::FromStr;

/// Number of raw units per whole unit (10^9).
pub const SCALE: i64 = 1_000_000_000;
const SCALE_DIGITS: usize = 9;

macro_rules! fixed_newtype {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
        #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
        #[cfg_attr(feature = "serde", serde(transparent))]
        pub struct $name(i64);

        impl $name {
            /// Zero.
            pub const ZERO: Self = Self(0);
            /// One whole unit.
            pub const ONE: Self = Self(SCALE);
            /// Largest representable value.
            pub const MAX: Self = Self(i64::MAX);
            /// Smallest representable value.
            pub const MIN: Self = Self(i64::MIN);

            /// Creates a value from raw units (1 raw unit = 1e-9).
            pub const fn from_raw(raw: i64) -> Self {
                Self(raw)
            }

            /// Returns the raw units (1 raw unit = 1e-9).
            pub const fn raw(self) -> i64 {
                self.0
            }

            /// Creates a value from a whole number of units, or `None` on overflow.
            pub const fn from_int(units: i64) -> Option<Self> {
                match units.checked_mul(SCALE) {
                    Some(raw) => Some(Self(raw)),
                    None => None,
                }
            }

            /// Checked addition.
            pub const fn checked_add(self, rhs: Self) -> Option<Self> {
                match self.0.checked_add(rhs.0) {
                    Some(raw) => Some(Self(raw)),
                    None => None,
                }
            }

            /// Checked subtraction.
            pub const fn checked_sub(self, rhs: Self) -> Option<Self> {
                match self.0.checked_sub(rhs.0) {
                    Some(raw) => Some(Self(raw)),
                    None => None,
                }
            }

            /// Checked negation.
            pub const fn checked_neg(self) -> Option<Self> {
                match self.0.checked_neg() {
                    Some(raw) => Some(Self(raw)),
                    None => None,
                }
            }

            /// Checked multiplication by an integer factor.
            pub const fn checked_mul_int(self, factor: i64) -> Option<Self> {
                match self.0.checked_mul(factor) {
                    Some(raw) => Some(Self(raw)),
                    None => None,
                }
            }

            /// `true` if the value is zero.
            pub const fn is_zero(self) -> bool {
                self.0 == 0
            }

            /// `true` if the value is below zero.
            pub const fn is_negative(self) -> bool {
                self.0 < 0
            }

            /// `true` if the value is above zero.
            pub const fn is_positive(self) -> bool {
                self.0 > 0
            }

            /// Absolute value, or `None` for `MIN`.
            pub const fn checked_abs(self) -> Option<Self> {
                match self.0.checked_abs() {
                    Some(raw) => Some(Self(raw)),
                    None => None,
                }
            }

            /// `true` if the value is an exact multiple of `increment` (e.g. a tick or lot size).
            /// Always `false` for a non-positive increment.
            pub const fn is_multiple_of(self, increment: Self) -> bool {
                increment.0 > 0 && self.0 % increment.0 == 0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write_decimal(f, self.0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}(", stringify!($name))?;
                write_decimal(f, self.0)?;
                write!(f, ")")
            }
        }

        impl FromStr for $name {
            type Err = CoreError;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                parse_decimal(s).map(Self)
            }
        }
    };
}

fixed_newtype!(
    /// A price in quote-currency units, scale 1e-9.
    Price
);
fixed_newtype!(
    /// A quantity in base units, scale 1e-9.
    Qty
);
fixed_newtype!(
    /// A monetary amount (price × quantity), scale 1e-9.
    Notional
);

impl Price {
    /// `price × qty` as a [`Notional`], rounded half-to-even at the 9th decimal place.
    /// Returns `None` if the result doesn't fit.
    pub fn checked_mul_qty(self, qty: Qty) -> Option<Notional> {
        let product = i128::from(self.0) * i128::from(qty.0);
        let raw = div_round_half_even(product, i128::from(SCALE));
        i64::try_from(raw).ok().map(Notional)
    }
}

/// Divides `num` by a positive `den`, rounding half to even (banker's rounding).
fn div_round_half_even(num: i128, den: i128) -> i128 {
    debug_assert!(den > 0);
    let q = num.div_euclid(den);
    let r = num.rem_euclid(den); // 0 <= r < den
    let twice = r * 2;
    if twice > den || (twice == den && q % 2 != 0) {
        q + 1
    } else {
        q
    }
}

fn write_decimal(f: &mut fmt::Formatter<'_>, raw: i64) -> fmt::Result {
    let v = i128::from(raw);
    let sign = if v < 0 { "-" } else { "" };
    let abs = v.unsigned_abs();
    let scale = SCALE as u128;
    let int = abs / scale;
    let frac = abs % scale;
    if frac == 0 {
        write!(f, "{sign}{int}")
    } else {
        let digits = format!("{frac:0width$}", width = SCALE_DIGITS);
        write!(f, "{sign}{int}.{}", digits.trim_end_matches('0'))
    }
}

fn parse_decimal(input: &str) -> Result<i64, CoreError> {
    let err = |reason| CoreError::InvalidDecimal {
        input: input.to_owned(),
        reason,
    };
    let (negative, body) = match input.as_bytes().first() {
        Some(b'-') => (true, &input[1..]),
        Some(b'+') => (false, &input[1..]),
        _ => (false, input),
    };
    let (int_part, frac_part) = match body.split_once('.') {
        Some((i, fr)) => (i, fr),
        None => (body, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return Err(err("no digits"));
    }
    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(err("only digits, one '.', and a leading sign are allowed"));
    }
    if body.ends_with('.') {
        return Err(err("trailing '.'"));
    }
    if frac_part.len() > SCALE_DIGITS {
        return Err(err("more than 9 decimal places"));
    }
    let mut raw: i128 = 0;
    for b in int_part.bytes() {
        raw = raw * 10 + i128::from(b - b'0');
        if raw > i128::from(i64::MAX) / i128::from(SCALE) + 1 {
            return Err(err("out of range"));
        }
    }
    raw *= i128::from(SCALE);
    let mut frac: i128 = 0;
    for b in frac_part.bytes() {
        frac = frac * 10 + i128::from(b - b'0');
    }
    for _ in frac_part.len()..SCALE_DIGITS {
        frac *= 10;
    }
    raw += frac;
    if negative {
        raw = -raw;
    }
    i64::try_from(raw).map_err(|_| err("out of range"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn p(s: &str) -> Price {
        s.parse().unwrap()
    }

    #[test]
    fn parses_and_formats() {
        assert_eq!(p("1").raw(), SCALE);
        assert_eq!(p("0.000000001").raw(), 1);
        assert_eq!(p("-12.5").raw(), -12_500_000_000);
        assert_eq!(p(".5").raw(), 500_000_000);
        assert_eq!(p("+3").raw(), 3 * SCALE);
        assert_eq!(p("42000.10").to_string(), "42000.1");
        assert_eq!(p("-0.000000001").to_string(), "-0.000000001");
        assert_eq!(Price::ZERO.to_string(), "0");
        assert_eq!(format!("{:?}", p("1.5")), "Price(1.5)");
    }

    #[test]
    fn rejects_bad_input() {
        for bad in [
            "",
            "-",
            ".",
            "1.",
            "1.2.3",
            "abc",
            "1e5",
            "1.0000000001",
            "99999999999",
            " 1",
        ] {
            assert!(bad.parse::<Price>().is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn extremes_round_trip() {
        for v in [Price::MAX, Price::MIN, Price::ZERO, Price::ONE] {
            assert_eq!(v.to_string().parse::<Price>().unwrap(), v);
        }
    }

    #[test]
    fn notional_rounds_half_even() {
        // 0.000000001 * 0.5 = 0.0000000005 -> rounds to even (0)
        let half = Qty::from_raw(500_000_000);
        assert_eq!(Price::from_raw(1).checked_mul_qty(half).unwrap().raw(), 0);
        // 0.000000003 * 0.5 = 0.0000000015 -> rounds to even (2)
        assert_eq!(
            Price::from_raw(3)
                .checked_mul_qty(Qty::from_raw(500_000_000))
                .unwrap()
                .raw(),
            2
        );
        assert_eq!(
            p("100")
                .checked_mul_qty(Qty::from_raw(2 * SCALE))
                .unwrap()
                .to_string(),
            "200"
        );
        assert!(
            Price::MAX
                .checked_mul_qty(Qty::from_raw(2 * SCALE))
                .is_none()
        );
    }

    #[test]
    fn checked_ops_never_wrap() {
        assert!(Price::MAX.checked_add(Price::from_raw(1)).is_none());
        assert!(Price::MIN.checked_sub(Price::from_raw(1)).is_none());
        assert!(Price::MIN.checked_neg().is_none());
        assert!(Price::MIN.checked_abs().is_none());
        assert!(Price::from_int(i64::MAX).is_none());
    }

    #[test]
    fn tick_multiples() {
        let tick = p("0.01");
        assert!(p("100.25").is_multiple_of(tick));
        assert!(!p("100.255").is_multiple_of(tick));
        assert!(!p("1").is_multiple_of(Price::ZERO));
    }

    proptest! {
        #[test]
        fn display_parse_round_trip(raw in any::<i64>()) {
            let v = Price::from_raw(raw);
            prop_assert_eq!(v.to_string().parse::<Price>().unwrap(), v);
        }

        #[test]
        fn add_matches_i128(a in any::<i64>(), b in any::<i64>()) {
            let exact = i128::from(a) + i128::from(b);
            let got = Qty::from_raw(a).checked_add(Qty::from_raw(b));
            match i64::try_from(exact) {
                Ok(e) => prop_assert_eq!(got, Some(Qty::from_raw(e))),
                Err(_) => prop_assert_eq!(got, None),
            }
        }

        #[test]
        fn notional_within_half_unit(pr in -1_000_000_000_000i64..1_000_000_000_000, q in -1_000_000_000_000i64..1_000_000_000_000) {
            let n = Price::from_raw(pr).checked_mul_qty(Qty::from_raw(q)).unwrap();
            let exact = i128::from(pr) * i128::from(q);
            let diff = (i128::from(n.raw()) * i128::from(SCALE) - exact).abs();
            prop_assert!(diff * 2 <= i128::from(SCALE));
        }
    }
}
