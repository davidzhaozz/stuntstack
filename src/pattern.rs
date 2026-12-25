//! Event patterns, as used by EventBridge rules and SNS filter policies.
use serde_json::{Map, Value};
use std::net::IpAddr;

type Check = Result<(), String>;

/// Checks that a pattern is well formed, so mistakes show up when a rule is saved.
pub fn validate(p: &Value) -> Check {
    let o = p.as_object().filter(|o| !o.is_empty()).ok_or("Filter is not an object with at least one field")?;
    for (k, v) in o {
        match v {
            Value::Array(alternatives) if k == "$or" => alternatives.iter().try_for_each(validate)?,
            Value::Array(m) if m.is_empty() => return Err(format!("Empty arrays are not allowed at {k}")),
            Value::Array(m) => m.iter().try_for_each(matcher)?,
            Value::Object(_) => validate(v)?,
            _ => return Err(format!("\"{k}\" must be an object or an array")),
        }
    }
    Ok(())
}

fn matcher(m: &Value) -> Check {
    let o = match m {
        Value::Object(o) => o,
        Value::Array(_) => return Err("Match value must be String, number, true, false, or null".into()),
        _ => return Ok(()),
    };
    let (k, v) = o.iter().next().filter(|_| o.len() == 1).ok_or("Only one key allowed in match expression")?;
    let text_or_folded = |v: &Value| v.is_string() || v["equals-ignore-case"].is_string();
    let ok = match k.as_str() {
        "prefix" | "suffix" => text_or_folded(v),
        "equals-ignore-case" => v.is_string(),
        "wildcard" => v.as_str().is_some_and(|w| !w.contains("**")),
        "exists" => v.is_boolean(),
        "cidr" => v.as_str().is_some_and(|c| parse_cidr(c).is_some()),
        "numeric" => comparisons(v).is_some(),
        "anything-but" => match v {
            Value::Array(a) => !a.is_empty() && a.iter().all(|x| x.is_string() || x.is_number()),
            Value::Object(o) => {
                o.len() == 1 && o.iter().all(|(k, v)| matches!(k.as_str(), "prefix" | "suffix" | "equals-ignore-case" | "wildcard")
                    && (v.is_string() || v.as_array().is_some_and(|a| !a.is_empty() && a.iter().all(Value::is_string))))
            }
            _ => v.is_string() || v.is_number(),
        },
        _ => return Err(format!("Unrecognized match type {k}")),
    };
    if ok { Ok(()) } else { Err(format!("Invalid value for match type {k}")) }
}

pub fn matches(p: &Value, event: &Value) -> bool {
    p.as_object().is_some_and(|p| fields(p, Some(event)))
}

fn fields(p: &Map<String, Value>, event: Option<&Value>) -> bool {
    p.iter().all(|(k, want)| {
        if k == "$or" && let Value::Array(any) = want {
            return any.iter().any(|p| p.as_object().is_some_and(|p| fields(p, event)));
        }
        let got = event.and_then(|e| e.get(k));
        match want {
            Value::Object(inner) => match got {
                // Any one element of a list may match, but one element has to match everything.
                Some(Value::Array(items)) if !items.is_empty() => items.iter().any(|i| fields(inner, Some(i))),
                _ => fields(inner, got),
            },
            Value::Array(options) => options.iter().any(|o| leaf(o, got)),
            _ => false,
        }
    })
}

fn leaf(want: &Value, got: Option<&Value>) -> bool {
    if let Some(exists) = want.get("exists").and_then(Value::as_bool) {
        return exists == got.is_some_and(|g| !g.is_object());
    }
    match got {
        Some(Value::Array(items)) => items.iter().any(|i| one(want, i)),
        Some(g) => one(want, g),
        None => false,
    }
}

fn equal(a: &Value, b: &Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(a), Some(b)) => a == b,
        _ => a == b,
    }
}

fn one(want: &Value, got: &Value) -> bool {
    let Some((kind, arg)) = want.as_object().and_then(|o| o.iter().next()) else { return equal(want, got) };
    let text = got.as_str();
    match kind.as_str() {
        "numeric" => match (got.as_f64(), comparisons(arg)) {
            (Some(n), Some(c)) => c.iter().all(|(op, v)| match *op {
                "=" => n == *v,
                "<" => n < *v,
                "<=" => n <= *v,
                ">" => n > *v,
                _ => n >= *v,
            }),
            _ => false,
        },
        "cidr" => text.and_then(|t| t.parse().ok()).zip(arg.as_str().and_then(parse_cidr)).is_some_and(|(ip, (net, bits))| in_network(ip, net, bits)),
        "anything-but" => match arg {
            Value::Array(a) => !got.is_object() && !a.iter().any(|x| equal(x, got)),
            Value::Object(o) => {
                let (k, v) = o.iter().next().unwrap();
                let list = v.as_array().cloned().unwrap_or_else(|| vec![v.clone()]);
                text.is_some_and(|t| !list.iter().any(|v| string(k, v, t)))
            }
            _ => !got.is_object() && !equal(arg, got),
        },
        k => text.is_some_and(|t| string(k, arg, t)),
    }
}

fn string(kind: &str, arg: &Value, text: &str) -> bool {
    // {"prefix": {"equals-ignore-case": "x"}} compares without regard to case.
    let folded = arg["equals-ignore-case"].as_str().map(str::to_lowercase);
    let lower;
    let (want, text) = match &folded {
        Some(f) => {
            lower = text.to_lowercase();
            (f.as_str(), lower.as_str())
        }
        None => (arg.as_str().unwrap_or(""), text),
    };
    match kind {
        "prefix" => text.starts_with(want),
        "suffix" => text.ends_with(want),
        "equals-ignore-case" => text.to_lowercase() == want.to_lowercase(),
        "wildcard" => wildcard(want.as_bytes(), text.as_bytes()),
        _ => false,
    }
}

/// `*` matches anything; a backslash makes the next character ordinary.
fn wildcard(p: &[u8], t: &[u8]) -> bool {
    let (mut i, mut j, mut star) = (0, 0, None);
    while j < t.len() {
        let (literal, width) = match p.get(i) {
            Some(b'\\') if i + 1 < p.len() => (Some(p[i + 1]), 2),
            Some(b'*') => {
                star = Some((i + 1, j));
                i += 1;
                continue;
            }
            c => (c.copied(), 1),
        };
        if literal == Some(t[j]) {
            i += width;
            j += 1;
        } else if let Some((after, from)) = star {
            star = Some((after, from + 1));
            (i, j) = (after, from + 1);
        } else {
            return false;
        }
    }
    p[i..].iter().all(|c| *c == b'*')
}

fn comparisons(v: &Value) -> Option<Vec<(&str, f64)>> {
    let a = v.as_array().filter(|a| matches!(a.len(), 2 | 4))?;
    a.chunks(2).map(|c| {
        let op = c[0].as_str().filter(|o| matches!(*o, "=" | "<" | "<=" | ">" | ">="))?;
        Some((op, c[1].as_f64()?))
    }).collect()
}

fn parse_cidr(s: &str) -> Option<(IpAddr, u32)> {
    let (ip, bits) = s.split_once('/')?;
    let (ip, bits): (IpAddr, u32) = (ip.parse().ok()?, bits.parse().ok()?);
    (bits <= if ip.is_ipv4() { 32 } else { 128 }).then_some((ip, bits))
}

fn in_network(ip: IpAddr, net: IpAddr, bits: u32) -> bool {
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(b)) => bits == 0 || (u32::from(a) ^ u32::from(b)) >> (32 - bits) == 0,
        (IpAddr::V6(a), IpAddr::V6(b)) => bits == 0 || (u128::from(a) ^ u128::from(b)) >> (128 - bits) == 0,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matching() {
        let e = json!({"source": "shop", "detail": {"state": "paid", "total": 12.5, "ip": "10.0.0.7", "tags": ["a", "b"], "none": null, "lines": [{"sku": "x", "n": 1}, {"sku": "y", "n": 2}]}});
        for (want, detail) in [
            (true, json!({"state": ["paid", "sent"]})), (false, json!({"state": ["sent"]})),
            (true, json!({"state": [{"prefix": "pa"}]})), (true, json!({"state": [{"suffix": "id"}]})), (true, json!({"state": [{"prefix": {"equals-ignore-case": "PA"}}]})),
            (true, json!({"state": [{"equals-ignore-case": "PAID"}]})), (true, json!({"state": [{"wildcard": "p*d"}]})), (false, json!({"state": [{"wildcard": "p*x"}]})),
            (true, json!({"total": [{"numeric": [">", 10, "<=", 12.5]}]})), (false, json!({"total": [{"numeric": ["<", 10]}]})),
            (true, json!({"ip": [{"cidr": "10.0.0.0/24"}]})), (false, json!({"ip": [{"cidr": "10.0.1.0/24"}]})),
            (true, json!({"tags": ["b"]})), (false, json!({"tags": ["c"]})), (true, json!({"none": [null]})),
            (true, json!({"missing": [{"exists": false}]})), (true, json!({"missing": {"deep": [{"exists": false}]}})), (false, json!({"state": [{"exists": false}]})), (true, json!({"state": [{"exists": true}]})),
            (true, json!({"state": [{"anything-but": ["sent"]}]})), (false, json!({"state": [{"anything-but": "paid"}]})), (false, json!({"state": [{"anything-but": {"prefix": "pa"}}]})), (false, json!({"missing": [{"anything-but": "x"}]})),
            (true, json!({"lines": {"sku": ["x"], "n": [1]}})), (false, json!({"lines": {"sku": ["x"], "n": [2]}})),
            (true, json!({"$or": [{"state": ["sent"]}, {"total": [12.5]}]})), (false, json!({"$or": [{"state": ["sent"]}, {"total": [1]}]})),
        ] {
            let p = json!({"source": ["shop"], "detail": detail});
            validate(&p).unwrap();
            assert_eq!(matches(&p, &e), want, "{p}");
        }
    }
    #[test]
    fn mistakes_are_refused() {
        for p in [json!({}), json!([]), json!({"source": "shop"}), json!({"source": []}), json!({"a": [{"prefx": "b"}]}), json!({"a": [{"numeric": ["~", 1]}]}), json!({"a": [{"cidr": "10.0.0.0/33"}]})] {
            assert!(validate(&p).is_err(), "{p}");
        }
    }
}
