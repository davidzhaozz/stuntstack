//! DynamoDB attribute values: checking, exact decimal numbers, sizes and sort order.
use crate::error::{AwsError, Result};
use base64::{Engine, prelude::BASE64_STANDARD as B64};
use serde_json::{Map, Value, json};
use std::cmp::Ordering;

pub type Item = Map<String, Value>;

pub fn invalid(m: impl Into<String>) -> AwsError {
    AwsError::new(400, "ValidationException", m)
}

/// An exact decimal: 0.d1d2d3... times ten to the power `exp`. No digits means zero.
#[derive(Clone, Debug, PartialEq)]
pub struct Num {
    neg: bool,
    digits: Vec<u8>,
    exp: i32,
}

impl Num {
    pub fn parse(s: &str) -> Result<Num> {
        let bad = || invalid(format!("The parameter cannot be converted to a numeric value: {s}"));
        let t = s.trim();
        let (neg, t) = match t.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, t.strip_prefix('+').unwrap_or(t)),
        };
        let (mantissa, power) = match t.split_once(['e', 'E']) {
            Some((m, p)) => (m, p.parse::<i32>().map_err(|_| bad())?),
            None => (t, 0),
        };
        let (whole, part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        if whole.len() + part.len() == 0 || !(whole.bytes().chain(part.bytes())).all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        let digits = whole.bytes().chain(part.bytes()).map(|b| b - b'0').collect();
        Num { neg, digits, exp: (whole.len() as i32).saturating_add(power) }.tidy()
    }

    fn tidy(mut self) -> Result<Num> {
        let zeros = self.digits.iter().take_while(|d| **d == 0).count();
        self.digits.drain(..zeros);
        self.exp = self.exp.saturating_sub(zeros as i32);
        while self.digits.last() == Some(&0) {
            self.digits.pop();
        }
        if self.digits.is_empty() {
            return Ok(Num { neg: false, digits: vec![], exp: 0 });
        }
        if self.digits.len() > 38 {
            return Err(invalid("Attempting to store more than 38 significant digits in a Number"));
        }
        if self.exp > 126 {
            return Err(invalid("Number overflow. Attempting to store a number with magnitude larger than supported range"));
        }
        if self.exp < -129 {
            return Err(invalid("Number underflow. Attempting to store a number with magnitude smaller than supported range"));
        }
        Ok(self)
    }

    pub fn negate(mut self) -> Num {
        self.neg = !self.neg && !self.digits.is_empty();
        self
    }

    fn size_cmp(&self, o: &Num) -> Ordering {
        match (self.digits.is_empty(), o.digits.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            _ => self.exp.cmp(&o.exp).then_with(|| self.digits.cmp(&o.digits)),
        }
    }

    pub fn cmp(&self, o: &Num) -> Ordering {
        match (self.neg, o.neg) {
            (false, true) => Ordering::Greater,
            (true, false) => Ordering::Less,
            (false, false) => self.size_cmp(o),
            (true, true) => o.size_cmp(self),
        }
    }

    pub fn add(&self, o: &Num) -> Result<Num> {
        if self.digits.is_empty() || o.digits.is_empty() {
            return Ok(if self.digits.is_empty() { o.clone() } else { self.clone() });
        }
        let (big, small) = if self.size_cmp(o) == Ordering::Less { (o, self) } else { (self, o) };
        let low = (big.exp - big.digits.len() as i32).min(small.exp - small.digits.len() as i32);
        // One extra digit in front leaves room for a carry.
        let top = big.exp + 1;
        let place = |n: &Num, i: i32| usize::try_from(i - (top - n.exp)).ok().and_then(|k| n.digits.get(k).copied()).unwrap_or(0);
        let len = (top - low) as usize;
        let mut out = vec![0u8; len];
        let mut carry = 0i8;
        for i in (0..len).rev() {
            let (a, b) = (place(big, i as i32) as i8, place(small, i as i32) as i8);
            let mut d = if big.neg == small.neg { a + b + carry } else { a - b + carry };
            carry = 0;
            if d >= 10 {
                (d, carry) = (d - 10, 1);
            } else if d < 0 {
                (d, carry) = (d + 10, -1);
            }
            out[i] = d as u8;
        }
        Num { neg: big.neg, digits: out, exp: top }.tidy()
    }

    /// Bytes that sort in the same order as the numbers.
    pub fn sort_key(&self) -> Vec<u8> {
        if self.digits.is_empty() {
            return vec![1];
        }
        let mut k = vec![2];
        k.extend(((self.exp + 1000) as u16).to_be_bytes());
        k.extend(self.digits.iter().map(|d| d + 1));
        k.push(0);
        if self.neg {
            k = k[1..].iter().map(|b| 255 - b).collect();
            k.insert(0, 0);
        }
        k
    }
}

impl std::fmt::Display for Num {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        if self.digits.is_empty() {
            return write!(f, "0");
        }
        let d: String = self.digits.iter().map(|d| (d + b'0') as char).collect();
        let sign = if self.neg { "-" } else { "" };
        let exp = self.exp;
        if exp <= 0 {
            write!(f, "{sign}0.{}{d}", "0".repeat(-exp as usize))
        } else if d.len() <= exp as usize {
            write!(f, "{sign}{d}{}", "0".repeat(exp as usize - d.len()))
        } else {
            write!(f, "{sign}{}.{}", &d[..exp as usize], &d[exp as usize..])
        }
    }
}

pub fn number(v: &Value) -> Option<Num> {
    Num::parse(v["N"].as_str()?).ok()
}

/// The type letter and content, such as ("S", "text").
pub fn parts(v: &Value) -> (&str, &Value) {
    v.as_object().and_then(|o| o.iter().next()).map_or(("", &Value::Null), |(k, v)| (k.as_str(), v))
}

/// Checks a value and rewrites it in one standard form, so equal values are identical.
pub fn clean(v: &Value, depth: usize) -> Result<Value> {
    let o = v.as_object().filter(|o| o.len() == 1)
        .ok_or_else(|| invalid("Supplied AttributeValue is empty, must contain exactly one of the supported datatypes"))?;
    if depth > 32 {
        return Err(invalid("Nesting Levels have exceeded supported limits"));
    }
    let (kind, x) = o.iter().next().unwrap();
    let wrong = || AwsError::new(400, "SerializationException", format!("The value for {kind} has the wrong type"));
    let text = |x: &Value| x.as_str().map(String::from).ok_or_else(wrong);
    let binary = |x: &Value| x.as_str().and_then(|s| B64.decode(s).ok()).ok_or_else(wrong);
    let set = |mut items: Vec<Value>, same: &dyn Fn(&Value, &Value) -> Ordering| -> Result<Value> {
        if items.is_empty() {
            return Err(invalid("One or more parameter values were invalid: A set may not be empty"));
        }
        items.sort_by(same);
        if items.windows(2).any(|w| w[0] == w[1]) {
            return Err(invalid(format!("One or more parameter values were invalid: Input collection {} contains duplicates.", x)));
        }
        Ok(Value::Array(items))
    };
    let list = || x.as_array().ok_or_else(wrong);
    let inner = match kind.as_str() {
        "S" => json!(text(x)?),
        "N" => json!(Num::parse(&text(x)?)?.to_string()),
        "B" => json!(B64.encode(binary(x)?)),
        "BOOL" if x.is_boolean() => x.clone(),
        "NULL" if x.is_boolean() => {
            if x == false {
                return Err(invalid("One or more parameter values were invalid: Null attribute value types must have the value of true"));
            }
            x.clone()
        }
        "M" => Value::Object(clean_item(x.as_object().ok_or_else(wrong)?, depth + 1)?),
        "L" => Value::Array(list()?.iter().map(|v| clean(v, depth + 1)).collect::<Result<_>>()?),
        "SS" => set(list()?.iter().map(|v| text(v).map(|t| json!(t))).collect::<Result<_>>()?, &|a, b| a.as_str().cmp(&b.as_str()))?,
        "BS" => set(list()?.iter().map(|v| binary(v).map(|b| json!(B64.encode(b)))).collect::<Result<_>>()?, &|a, b| a.as_str().cmp(&b.as_str()))?,
        "NS" => {
            let mut n = list()?.iter().map(|v| Num::parse(&text(v)?)).collect::<Result<Vec<_>>>()?;
            n.sort_by(Num::cmp);
            set(n.iter().map(|n| json!(n.to_string())).collect(), &|_, _| Ordering::Equal)?
        }
        "BOOL" | "NULL" => return Err(wrong()),
        _ => return Err(invalid("Supplied AttributeValue is empty, must contain exactly one of the supported datatypes")),
    };
    Ok(json!({kind: inner}))
}

pub fn clean_item(o: &Item, depth: usize) -> Result<Item> {
    o.iter().map(|(k, v)| {
        if k.is_empty() {
            return Err(invalid("One or more parameter values were invalid: Empty attribute name"));
        }
        Ok((k.clone(), clean(v, depth)?))
    }).collect()
}

/// Size in bytes, by the rules DynamoDB publishes.
pub fn size(v: &Value) -> usize {
    let (kind, x) = parts(v);
    let digits = |s: &str| s.bytes().filter(u8::is_ascii_digit).count().div_ceil(2) + 1;
    match kind {
        "S" => x.as_str().map_or(0, str::len),
        "N" => digits(x.as_str().unwrap_or("")),
        "B" => x.as_str().and_then(|s| B64.decode(s).ok()).map_or(0, |b| b.len()),
        "SS" => x.as_array().into_iter().flatten().map(|s| s.as_str().map_or(0, str::len)).sum(),
        "NS" => x.as_array().into_iter().flatten().map(|s| digits(s.as_str().unwrap_or(""))).sum(),
        "BS" => x.as_array().into_iter().flatten().map(|s| s.as_str().map_or(0, |s| s.len() * 3 / 4)).sum(),
        "L" => 3 + x.as_array().into_iter().flatten().map(|v| 1 + size(v)).sum::<usize>(),
        "M" => 3 + x.as_object().into_iter().flatten().map(|(k, v)| 1 + k.len() + size(v)).sum::<usize>(),
        _ => 1,
    }
}
pub fn item_size(i: &Item) -> usize {
    i.iter().map(|(k, v)| k.len() + size(v)).sum()
}

/// Bytes for a key attribute that sort the way DynamoDB sorts it.
pub fn key_bytes(v: &Value) -> Option<Vec<u8>> {
    let (kind, x) = parts(v);
    match kind {
        "S" => Some(x.as_str()?.as_bytes().to_vec()),
        "B" => B64.decode(x.as_str()?).ok(),
        "N" => Some(number(v)?.sort_key()),
        _ => None,
    }
}

/// Orders two values of the same type; None if they cannot be ordered.
pub fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    if parts(a).0 != parts(b).0 {
        return None;
    }
    Some(key_bytes(a)?.cmp(&key_bytes(b)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str) -> Num {
        Num::parse(s).unwrap()
    }

    #[test]
    fn numbers_are_exact() {
        for (a, b) in [("1", "1"), ("-0", "0"), ("001.500", "1.5"), ("1e3", "1000"), ("1.5E-3", "0.0015"), ("123.456", "123.456"), (".5", "0.5"), ("-12e1", "-120"), ("99999999999999999999999999999999999999", "99999999999999999999999999999999999999")] {
            assert_eq!(n(a).to_string(), b);
        }
        for (a, b, sum) in [("0.1", "0.2", "0.3"), ("99.9", "0.1", "100"), ("5", "-7", "-2"), ("-5", "5", "0"), ("1000000", "0.000001", "1000000.000001"), ("12345678901234567890123456789012345678", "1", "12345678901234567890123456789012345679"), ("-1.5", "-2.5", "-4"), ("100", "-0.01", "99.99")] {
            assert_eq!(n(a).add(&n(b)).unwrap().to_string(), sum, "{a} + {b}");
            assert_eq!(n(b).add(&n(a)).unwrap().to_string(), sum, "{b} + {a}");
        }
        for bad in ["", "abc", "1.2.3", "1e", "--1", "NaN", "1e200", "1e-200", "123456789012345678901234567890123456789", "1e99999999999"] {
            assert!(Num::parse(bad).is_err(), "{bad}");
        }
    }
    #[test]
    fn number_order() {
        let sorted = ["-1e100", "-20", "-3", "-2.5", "-2", "-0.001", "0", "1e-100", "0.5", "1", "1.01", "2", "10", "11", "100", "1e100"];
        for w in sorted.windows(2) {
            assert_eq!(n(w[0]).cmp(&n(w[1])), Ordering::Less, "{w:?}");
            assert!(n(w[0]).sort_key() < n(w[1]).sort_key(), "{w:?}");
        }
    }
    #[test]
    fn cleaning() {
        assert_eq!(clean(&json!({"NS": ["10", "2.0"]}), 0).unwrap(), json!({"NS": ["2", "10"]}));
        for bad in [json!({}), json!({"S": "a", "N": "1"}), json!({"SS": []}), json!({"SS": ["a", "a"]}), json!({"NS": ["1", "1.0"]}), json!({"N": "x"}), json!({"S": 1}), json!({"NULL": false}), json!({"X": "1"})] {
            assert!(clean(&bad, 0).is_err(), "{bad}");
        }
    }
}
