//! Exact comparison of JSON numbers as written. `serde_json` keeps each number's text here
//! (`arbitrary_precision`), so two distinct large integers never collapse into one `f64`. A number
//! is read as a sign, its significant digits and a power of ten, never expanded, so an exponent
//! such as `1e999999999` costs no more than `1`.

use std::cmp::Ordering;

use serde_json::{Number, Value};

use super::{Work, cost};

/// `±0.d1d2… × 10^exp`, with no leading or trailing zero digit. Zero has no digits and is never
/// negative, so equal values have equal fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Dec {
    neg: bool,
    digits: Vec<u8>,
    exp: i64,
}

impl Dec {
    /// The JSON number `text`, or `None` if it is not one or its exponent overflows `i64`.
    pub fn parse(text: &str) -> Option<Self> {
        let (neg, rest) = match text.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, text),
        };
        let (mantissa, exp) = match rest.find(['e', 'E']) {
            Some(i) => (&rest[..i], rest[i + 1..].parse::<i64>().ok()?),
            None => (rest, 0),
        };
        let (int, frac) = match mantissa.split_once('.') {
            Some((_, "")) => return None,
            Some((i, f)) => (i, f),
            None => (mantissa, ""),
        };
        let digits_only = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        if int.is_empty() || !digits_only(int) || !digits_only(frac) {
            return None;
        }
        let mut exp = exp.checked_add(i64::try_from(int.len()).ok()?)?;
        let mut digits: Vec<u8> = int.bytes().chain(frac.bytes()).collect();
        let leading = digits.iter().take_while(|&&d| d == b'0').count();
        digits.drain(..leading);
        exp = exp.checked_sub(i64::try_from(leading).ok()?)?;
        while digits.last() == Some(&b'0') {
            digits.pop();
        }
        if digits.is_empty() {
            return Some(Self::zero());
        }
        Some(Self { neg, digits, exp })
    }

    fn zero() -> Self {
        Self {
            neg: false,
            digits: Vec::new(),
            exp: 0,
        }
    }

    pub fn of(n: &Number) -> Option<Self> {
        Self::parse(&n.to_string())
    }

    pub fn count(n: usize) -> Self {
        Self::parse(&n.to_string()).unwrap_or_else(Self::zero)
    }

    /// No digit after the decimal point: `1.0` and `1e2` are integers, `1.5` and `1e-1` are not.
    pub fn is_integer(&self) -> bool {
        i64::try_from(self.digits.len()).is_ok_and(|n| n <= self.exp) || self.digits.is_empty()
    }

    pub fn is_negative(&self) -> bool {
        self.neg
    }

    fn magnitude(&self, other: &Self) -> Ordering {
        match (self.digits.is_empty(), other.digits.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => self
                .exp
                .cmp(&other.exp)
                .then_with(|| self.digits.cmp(&other.digits)),
        }
    }
}

impl Ord for Dec {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.neg, other.neg) {
            (false, true) => Ordering::Greater,
            (true, false) => Ordering::Less,
            (false, false) => self.magnitude(other),
            (true, true) => other.magnitude(self),
        }
    }
}

impl PartialOrd for Dec {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// JSON equality with numbers compared by value, as JSON Schema `enum` and `const` require. Each
/// pair of values it visits is paid for from `work` first, as their `cost`.
pub(super) fn same(a: &Value, b: &Value, work: &mut Work) -> Result<bool, String> {
    work.spend(cost(a) + cost(b))?;
    Ok(match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (Dec::of(x), Dec::of(y)) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        },
        (Value::Array(x), Value::Array(y)) => {
            if x.len() != y.len() {
                return Ok(false);
            }
            for (x, y) in x.iter().zip(y) {
                if !same(x, y, work)? {
                    return Ok(false);
                }
            }
            true
        }
        (Value::Object(x), Value::Object(y)) => {
            if x.len() != y.len() {
                return Ok(false);
            }
            for (k, v) in x {
                work.spend(1 + k.len() / 64)?;
                match y.get(k) {
                    Some(w) if same(v, w, work)? => {}
                    _ => return Ok(false),
                }
            }
            true
        }
        _ => a == b,
    })
}
