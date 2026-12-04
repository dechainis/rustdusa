//! Exact decimal arithmetic, as Medusa's `MathBN` does it with bignumber.js at its defaults:
//! addition, subtraction and multiplication are exact; division is rounded to 20 decimal places,
//! half away from zero. No amount ever goes through a float before it is written.

use num_bigint::BigInt;
use num_traits::{Signed, Zero};
use serde_json::Value;

/// bignumber.js `DECIMAL_PLACES`.
const DIVISION_PLACES: u32 = 20;
/// Medusa's `MEDUSA_EPSILON`: a total this small is written as 0.
const EPSILON: f64 = 0.0001;

/// `digits / 10^scale`.
#[derive(Clone, Debug, PartialEq)]
pub struct Dec {
    digits: BigInt,
    scale: u32,
}

fn pow10(n: u32) -> BigInt {
    BigInt::from(10).pow(n)
}

impl Dec {
    pub fn zero() -> Dec {
        Dec::from(0)
    }

    /// A plain decimal as Postgres or JSON writes it (`-12.50`); `None` for anything else.
    pub fn parse(text: &str) -> Option<Dec> {
        let text = text.trim();
        let (whole, frac) = text.split_once('.').unwrap_or((text, ""));
        let unsigned = whole.strip_prefix('-').unwrap_or(whole);
        if unsigned.is_empty() && frac.is_empty()
            || !unsigned.bytes().all(|b| b.is_ascii_digit())
            || !frac.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let digits: BigInt = format!("{whole}{frac}").parse().ok()?;
        Some(Dec {
            digits,
            scale: frac.len() as u32,
        })
    }

    fn aligned(&self, other: &Dec) -> (BigInt, BigInt, u32) {
        let scale = self.scale.max(other.scale);
        (
            &self.digits * pow10(scale - self.scale),
            &other.digits * pow10(scale - other.scale),
            scale,
        )
    }

    pub fn add(&self, other: &Dec) -> Dec {
        let (a, b, scale) = self.aligned(other);
        Dec {
            digits: a + b,
            scale,
        }
    }

    pub fn sub(&self, other: &Dec) -> Dec {
        let (a, b, scale) = self.aligned(other);
        Dec {
            digits: a - b,
            scale,
        }
    }

    pub fn mul(&self, other: &Dec) -> Dec {
        Dec {
            digits: &self.digits * &other.digits,
            scale: self.scale + other.scale,
        }
    }

    /// `self / other` to 20 decimal places, half away from zero. `None` when dividing by zero,
    /// where bignumber.js gives Infinity or NaN.
    pub fn div(&self, other: &Dec) -> Option<Dec> {
        if other.digits.is_zero() {
            return None;
        }
        // (a / 10^sa) / (b / 10^sb) * 10^P = a * 10^(P + sb) / (b * 10^sa)
        let numerator = &self.digits * pow10(DIVISION_PLACES + other.scale);
        let denominator = &other.digits * pow10(self.scale);
        let negative = numerator.is_negative() != denominator.is_negative();
        let (n, d) = (numerator.abs(), denominator.abs());
        let mut quotient = &n / &d;
        if (&n % &d) * 2 >= d {
            quotient += 1;
        }
        Some(Dec {
            digits: if negative { -quotient } else { quotient },
            scale: DIVISION_PLACES,
        })
    }

    pub fn is_zero(&self) -> bool {
        self.digits.is_zero()
    }

    pub fn abs(&self) -> Dec {
        Dec {
            digits: self.digits.abs(),
            scale: self.scale,
        }
    }

    pub fn le(&self, other: &Dec) -> bool {
        let (a, b, _) = self.aligned(other);
        a <= b
    }

    /// `1 / 10^places`.
    pub fn unit(places: u32) -> Dec {
        Dec {
            digits: BigInt::from(1),
            scale: places,
        }
    }

    /// The value as Medusa stores a raw big number: `toPrecision(20)` with the trailing zeros
    /// trimmed. `None` where bignumber.js would switch to exponential notation.
    pub fn to_raw(&self) -> Option<String> {
        const PRECISION: usize = 20;
        let negative = self.digits.is_negative();
        let mut digits = self.digits.abs();
        let mut scale = self.scale;
        let len = digits.to_string().len();
        if len > PRECISION {
            // Round half up to 20 significant digits.
            let drop = (len - PRECISION) as u32;
            if drop > scale {
                return None;
            }
            let unit = pow10(drop);
            let (q, r) = (&digits / &unit, &digits % &unit);
            digits = if r * 2 >= unit { q + 1 } else { q };
            scale -= drop;
        }
        let text = digits.to_string();
        let scale = scale as usize;
        // Below 1e-7 bignumber.js writes an exponent.
        if !digits.is_zero() && text.len() + 6 < scale {
            return None;
        }
        let padded = format!("{text:0>width$}", width = scale + 1);
        let (whole, frac) = padded.split_at(padded.len() - scale);
        let frac = frac.trim_end_matches('0');
        let sign = if negative && !digits.is_zero() {
            "-"
        } else {
            ""
        };
        Some(if frac.is_empty() {
            format!("{sign}{whole}")
        } else {
            format!("{sign}{whole}.{frac}")
        })
    }

    /// The value as a JavaScript number (`toNumber()`): the nearest double.
    pub fn to_f64(&self) -> f64 {
        let negative = self.digits.is_negative();
        let digits = self.digits.abs().to_string();
        let scale = self.scale as usize;
        let padded = format!("{digits:0>width$}", width = scale + 1);
        let (whole, frac) = padded.split_at(padded.len() - scale);
        format!("{}{whole}.{frac}", if negative { "-" } else { "" })
            .parse()
            .unwrap_or(f64::NAN)
    }

    /// The value as Medusa's `BigNumber.toJSON()` writes it: a number, 0 when within
    /// `MEDUSA_EPSILON` of zero. `None` when it is not finite.
    pub fn to_json(&self) -> Option<Value> {
        let n = self.to_f64();
        let n = if n.abs() <= EPSILON { 0.0 } else { n };
        serde_json::Number::from_f64(n).map(Value::Number)
    }
}

impl From<i64> for Dec {
    fn from(n: i64) -> Dec {
        Dec {
            digits: BigInt::from(n),
            scale: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Dec {
        Dec::parse(s).unwrap()
    }

    #[test]
    fn exact_sums_and_products() {
        assert_eq!(d("0.1").add(&d("0.2")).to_f64(), 0.3);
        assert_eq!(d("19.99").mul(&d("2")).to_f64(), 39.98);
        assert_eq!(d("1").sub(&d("0.9")).to_f64(), 0.1);
    }

    #[test]
    fn division_rounds_to_twenty_places_half_away_from_zero() {
        // new BigNumber(100).dividedBy(3).toString() -> 33.33333333333333333333
        assert_eq!(d("100").div(&d("3")).unwrap(), d("33.33333333333333333333"));
        // new BigNumber(10).dividedBy(1.19).toString() -> 8.40336134453781512605
        assert_eq!(
            d("10").div(&d("1.19")).unwrap(),
            d("8.40336134453781512605")
        );
        // new BigNumber(2).dividedBy(3) -> 0.66666666666666666667; negative mirrors it.
        assert_eq!(d("2").div(&d("3")).unwrap(), d("0.66666666666666666667"));
        assert_eq!(d("-2").div(&d("3")).unwrap(), d("-0.66666666666666666667"));
        assert!(d("1").div(&d("0")).is_none());
    }

    #[test]
    fn parses_only_plain_decimals() {
        assert_eq!(d("-12.50").to_f64(), -12.5);
        assert_eq!(d("7").to_f64(), 7.0);
        for bad in ["", ".", "1e5", "abc", "1.2.3", "--1"] {
            assert!(Dec::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn raw_is_twenty_significant_digits_trimmed() {
        // new BigNumber(x).toPrecision(20), trailing zeros trimmed
        assert_eq!(d("10").to_raw().unwrap(), "10");
        assert_eq!(d("0").to_raw().unwrap(), "0");
        assert_eq!(d("22.750").to_raw().unwrap(), "22.75");
        assert_eq!(
            d("10").div(&d("1.19")).unwrap().to_raw().unwrap(),
            "8.4033613445378151261"
        );
        assert_eq!(
            d("100").div(&d("3")).unwrap().to_raw().unwrap(),
            "33.333333333333333333"
        );
        assert_eq!(
            d("2").div(&d("3")).unwrap().to_raw().unwrap(),
            "0.66666666666666666667"
        );
        assert_eq!(d("-0.5").to_raw().unwrap(), "-0.5");
    }

    #[test]
    fn json_clamps_dust_to_zero() {
        assert_eq!(d("0.0001").to_json().unwrap().to_string(), "0.0");
        assert_eq!(d("0.00014").to_json().unwrap().to_string(), "0.00014");
        assert_eq!(d("-0.00005").to_json().unwrap().to_string(), "0.0");
    }
}
