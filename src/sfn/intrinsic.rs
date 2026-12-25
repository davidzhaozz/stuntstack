//! JSONPath fields: paths, variables, payload templates and the `States.*` functions.
use super::Fail;
use crate::jsonpath::Path;
use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::{Map, Value, json};

/// What the paths of a state can refer to.
pub struct Sight<'a> {
    pub input: &'a Value,
    pub context: &'a Value,
    pub vars: &'a Map<String, Value>,
}

/// Splits `$name.rest` into the variable and the path inside it.
fn variable(p: &str) -> Option<(&str, String)> {
    let rest = p.strip_prefix('$')?;
    let n = rest.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(rest.len());
    (n > 0).then(|| (&rest[..n], format!("${}", &rest[n..])))
}

/// Whether a path can be read, for checking a definition.
pub fn valid_path(p: &str) -> bool {
    if let Some(c) = p.strip_prefix("$$") { return Path::parse(&format!("${c}")).is_some() }
    match variable(p) { Some((_, rest)) => Path::parse(&rest).is_some(), None => Path::parse(p).is_some() }
}

impl Sight<'_> {
    pub fn path(&self, p: &str) -> Result<Value, Fail> {
        self.find(p)?.ok_or_else(|| Fail::runtime(format!("The JSONPath '{p}' could not be found in the input '{}'", short(if p.starts_with("$$") { self.context } else { self.input }))))
    }
    /// The same, but a missing value is `None`.
    pub fn find(&self, p: &str) -> Result<Option<Value>, Fail> {
        let bad = || Fail::runtime(format!("Invalid path '{p}'"));
        if let Some(c) = p.strip_prefix("$$") {
            return Ok(Path::parse(&format!("${c}")).ok_or_else(bad)?.get(self.context));
        }
        if let Some((name, rest)) = variable(p) {
            let Some(v) = self.vars.get(name) else { return Err(Fail::runtime(format!("The variable '{name}' has no value yet"))) };
            return Ok(Path::parse(&rest).ok_or_else(bad)?.get(v));
        }
        Ok(Path::parse(p).ok_or_else(bad)?.get(self.input))
    }

    /// Fills in a payload template: names that end in `.$` hold a path or a function.
    pub fn template(&self, t: &Value) -> Result<Value, Fail> {
        Ok(match t {
            Value::Object(o) => {
                let mut out = Map::new();
                for (k, v) in o {
                    match (k.strip_suffix(".$"), v) {
                        (Some(name), Value::String(s)) => out.insert(name.into(), self.value(s).map_err(|e| Fail { error: if e.error == "States.Runtime" && s.starts_with('$') { "States.ParameterPathFailure".into() } else { e.error }, ..e })?),
                        (Some(_), _) => return Err(Fail::runtime(format!("The value for the field '{k}' must be a valid JSONPath or a valid intrinsic function call"))),
                        _ => out.insert(k.clone(), self.template(v)?),
                    };
                }
                Value::Object(out)
            }
            Value::Array(a) => Value::Array(a.iter().map(|v| self.template(v)).collect::<Result<_, _>>()?),
            v => v.clone(),
        })
    }
    pub fn value(&self, s: &str) -> Result<Value, Fail> {
        if s.starts_with('$') { return self.path(s) }
        let c: Vec<char> = s.chars().collect();
        let mut r = Reader { c: &c, at: 0 };
        let call = r.call().filter(|_| { r.space(); r.at == c.len() }).ok_or_else(|| Fail::new("States.IntrinsicFailure", format!("Invalid intrinsic function call: {s}")))?;
        self.run(&call)
    }
    fn run(&self, a: &Arg) -> Result<Value, Fail> {
        match a {
            Arg::Value(v) => Ok(v.clone()),
            Arg::Path(p) => self.path(p),
            Arg::Call(name, args) => {
                let args = args.iter().map(|a| self.run(a)).collect::<Result<Vec<_>, _>>()?;
                function(name, &args).map_err(|why| Fail::new("States.IntrinsicFailure", format!("The function '{name}' had the following error: {why}")))
            }
        }
    }
}

/// Whether a function call can be read, for checking a definition.
pub fn valid_call(s: &str) -> bool {
    let c: Vec<char> = s.chars().collect();
    let mut r = Reader { c: &c, at: 0 };
    fn known(a: &Arg) -> bool { match a { Arg::Call(n, args) => NAMES.contains(&n.as_str()) && args.iter().all(known), Arg::Path(p) => valid_path(p), _ => true } }
    r.call().is_some_and(|a| known(&a)) && { r.space(); r.at == c.len() }
}
const NAMES: [&str; 18] = ["States.Format", "States.StringToJson", "States.JsonToString", "States.Array", "States.ArrayPartition", "States.ArrayContains", "States.ArrayRange", "States.ArrayGetItem", "States.ArrayLength", "States.ArrayUnique", "States.Base64Encode", "States.Base64Decode", "States.Hash", "States.JsonMerge", "States.MathRandom", "States.MathAdd", "States.StringSplit", "States.UUID"];

#[derive(Debug)]
enum Arg {
    Value(Value),
    Path(String),
    Call(String, Vec<Arg>),
}
struct Reader<'a> {
    c: &'a [char],
    at: usize,
}
impl Reader<'_> {
    fn space(&mut self) {
        while self.c.get(self.at).is_some_and(|c| c.is_whitespace()) { self.at += 1 }
    }
    fn call(&mut self) -> Option<Arg> {
        self.space();
        let from = self.at;
        while self.c.get(self.at).is_some_and(|c| c.is_alphanumeric() || "._".contains(*c)) { self.at += 1 }
        let name: String = self.c[from..self.at].iter().collect();
        if self.c.get(self.at) != Some(&'(') || name.is_empty() { return None }
        self.at += 1;
        let mut args = vec![];
        loop {
            self.space();
            if self.c.get(self.at) == Some(&')') { self.at += 1; return Some(Arg::Call(name, args)) }
            if !args.is_empty() { if self.c.get(self.at) != Some(&',') { return None } self.at += 1; self.space() }
            args.push(self.arg()?);
        }
    }
    fn arg(&mut self) -> Option<Arg> {
        match self.c.get(self.at)? {
            '\'' => {
                let mut s = String::new();
                self.at += 1;
                loop {
                    let c = *self.c.get(self.at)?;
                    self.at += 1;
                    match c {
                        '\'' => return Some(Arg::Value(json!(s))),
                        '\\' => {
                            let n = *self.c.get(self.at)?;
                            self.at += 1;
                            // \{ and \} stay escaped, since States.Format reads them.
                            match n { '{' | '}' => { s.push('\\'); s.push(n) } 'n' => s.push('\n'), 't' => s.push('\t'), n => s.push(n) }
                        }
                        c => s.push(c),
                    }
                }
            }
            '$' => {
                // A path ends at a comma or bracket that is not inside its own brackets or quotes.
                let (from, mut open, mut quote) = (self.at, 0, None);
                while let Some(c) = self.c.get(self.at) {
                    match (quote, c) {
                        (Some(q), c) if q == *c => quote = None,
                        (Some(_), _) => {}
                        (None, '\'' | '"') => quote = Some(*c),
                        (None, '[' | '(') => open += 1,
                        (None, ',' | ')') if open == 0 => break,
                        (None, ']' | ')') => open -= 1,
                        _ => {}
                    }
                    self.at += 1;
                }
                Some(Arg::Path(self.c[from..self.at].iter().collect::<String>().trim().into()))
            }
            _ => {
                let from = self.at;
                while self.c.get(self.at).is_some_and(|c| c.is_alphanumeric() || "+-.".contains(*c)) { self.at += 1 }
                let word: String = self.c[from..self.at].iter().collect();
                if let Ok(v) = serde_json::from_str(&word) { return Some(Arg::Value(v)) }
                self.at = from;
                self.call()
            }
        }
    }
}

pub fn hash(data: &str, how: &str) -> Option<String> {
    use sha2::Digest;
    Some(match how {
        "MD5" => hex::encode(md5::Md5::digest(data)),
        "SHA-1" => hex::encode(sha1::Sha1::digest(data)),
        "SHA-256" => hex::encode(sha2::Sha256::digest(data)),
        "SHA-384" => hex::encode(sha2::Sha384::digest(data)),
        "SHA-512" => hex::encode(sha2::Sha512::digest(data)),
        _ => return None,
    })
}
fn plain(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), String::from)
}
fn merge(a: &Value, b: &Value) -> Value {
    let (Value::Object(x), Value::Object(y)) = (a, b) else { return b.clone() };
    let mut out = x.clone();
    for (k, v) in y { let v = out.get(k).map_or(v.clone(), |old| merge(old, v)); out.insert(k.clone(), v); }
    Value::Object(out)
}

fn function(name: &str, a: &[Value]) -> Result<Value, String> {
    let count = |n: usize| if a.len() == n { Ok(()) } else { Err(format!("Invalid number of arguments, expected {n} but got {}", a.len())) };
    let array = |i: usize| a[i].as_array().ok_or(format!("Argument {} must be an array", i + 1));
    let text = |i: usize| a[i].as_str().ok_or(format!("Argument {} must be a string", i + 1));
    let whole = |i: usize| a[i].as_i64().or(a[i].as_f64().map(|f| f.round() as i64)).ok_or(format!("Argument {} must be an integer", i + 1));
    Ok(match name {
        "States.Format" => {
            let t: Vec<char> = a.first().and_then(Value::as_str).ok_or("Argument 1 must be a string")?.chars().collect();
            let (mut out, mut i, mut rest) = (String::new(), 0, a[1..].iter());
            while i < t.len() {
                match (t[i], t.get(i + 1)) {
                    ('\\', Some(c @ ('{' | '}' | '\\'))) => { out.push(*c); i += 1 }
                    ('{', Some('}')) => { out += &plain(rest.next().ok_or("There are more {} than arguments")?); i += 1 }
                    ('{' | '}', _) => return Err("matching braces are expected; escape others with \\\\".into()),
                    (c, _) => out.push(c),
                }
                i += 1;
            }
            if rest.next().is_some() { return Err("There are more arguments than {}".into()) }
            json!(out)
        }
        "States.StringToJson" => { count(1)?; if text(0)?.is_empty() { Value::Null } else { serde_json::from_str(text(0)?).map_err(|e| e.to_string())? } }
        "States.JsonToString" => { count(1)?; json!(a[0].to_string()) }
        "States.Array" => json!(a),
        "States.ArrayPartition" => { count(2)?; let n = whole(1)?; if n < 1 { return Err("The chunk size must be positive".into()) } array(0)?.chunks(n as usize).map(|c| json!(c)).collect() }
        "States.ArrayContains" => { count(2)?; json!(array(0)?.contains(&a[1])) }
        "States.ArrayRange" => {
            count(3)?;
            let (from, to, by) = (whole(0)?, whole(1)?, whole(2)?);
            if by == 0 { return Err("The step must not be 0".into()) }
            let n = (to - from) / by;
            if n >= 1000 { return Err("The array must not have more than 1000 items".into()) }
            if (to - from).signum() * by.signum() < 0 { json!([]) } else { (0..=n).map(|i| json!(from + i * by)).collect() }
        }
        "States.ArrayGetItem" => { count(2)?; array(0)?.get(usize::try_from(whole(1)?).unwrap_or(usize::MAX)).cloned().ok_or("The index is out of range")? }
        "States.ArrayLength" => { count(1)?; json!(array(0)?.len()) }
        "States.ArrayUnique" => { count(1)?; let mut out: Vec<Value> = vec![]; for v in array(0)? { if !out.contains(v) { out.push(v.clone()) } } json!(out) }
        "States.Base64Encode" => { count(1)?; json!(BASE64_STANDARD.encode(text(0)?)) }
        "States.Base64Decode" => { count(1)?; json!(String::from_utf8_lossy(&BASE64_STANDARD.decode(text(0)?).map_err(|e| e.to_string())?)) }
        "States.Hash" => { count(2)?; json!(hash(&plain(&a[0]), text(1)?).ok_or("The algorithm must be MD5, SHA-1, SHA-256, SHA-384 or SHA-512")?) }
        "States.JsonMerge" => {
            count(3)?;
            let (Value::Object(x), Value::Object(y)) = (&a[0], &a[1]) else { return Err("The first two arguments must be objects".into()) };
            if a[2] == true { merge(&a[0], &a[1]) } else { let mut out = x.clone(); out.extend(y.clone()); Value::Object(out) }
        }
        "States.MathRandom" => {
            if !(2..=3).contains(&a.len()) { return Err("two or three arguments are expected".into()) }
            let (from, to) = (whole(0)?, whole(1)?);
            if to <= from { return Err("The end must be larger than the start".into()) }
            let bits = if a.len() == 3 { u64::from_str_radix(&hash(&a[2].to_string(), "SHA-256").unwrap()[..15], 16).unwrap() } else { uuid::Uuid::new_v4().as_u128() as u64 };
            json!(from + (bits % (to - from) as u64) as i64)
        }
        "States.MathAdd" => { count(2)?; json!(whole(0)? + whole(1)?) }
        "States.StringSplit" => { count(2)?; let by: Vec<char> = text(1)?.chars().collect(); json!(text(0)?.split(|c| by.contains(&c)).filter(|s| !s.is_empty()).collect::<Vec<_>>()) }
        "States.UUID" => { count(0)?; json!(uuid::Uuid::new_v4().to_string()) }
        _ => return Err("there is no such function".into()),
    })
}

/// Text that is short enough for a message.
pub fn short(v: &Value) -> String {
    let s = v.to_string();
    if s.len() <= 500 { s } else { format!("{}...", s.chars().take(500).collect::<String>()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn templates() {
        let (input, context) = (json!({"a": {"b": [1, 2, 3]}, "s": "x,y", "n": 5}), json!({"Execution": {"Name": "e"}}));
        let vars = json!({"v": {"k": "in v"}, "n1": 7});
        let s = Sight { input: &input, context: &context, vars: vars.as_object().unwrap() };
        let got = s.template(&json!({"one.$": "$.a.b[1]", "ctx.$": "$$.Execution.Name", "var.$": "$v.k", "whole.$": "$n1", "keep": [{"x.$": "$.n"}],
            "f.$": "States.Format('{} \\{ok\\} {}', $.n, States.ArrayLength($.a.b))", "split.$": "States.StringSplit($.s, ',')", "add.$": "States.MathAdd($.n, -1)", "many.$": "$.a.b[?(@ > 1)]"})).unwrap();
        assert_eq!(got, json!({"one": 2, "ctx": "e", "var": "in v", "whole": 7, "keep": [{"x": 5}], "f": "5 {ok} 3", "split": ["x", "y"], "add": 4, "many": [2, 3]}));
        assert_eq!(s.template(&json!({"a.$": "$.none"})).unwrap_err().error, "States.ParameterPathFailure");
        assert_eq!(s.template(&json!({"a.$": "States.ArrayGetItem($.a.b, 9)"})).unwrap_err().error, "States.IntrinsicFailure");
        assert_eq!(s.value("States.JsonMerge($.a, States.StringToJson('{\"b\":0,\"c\":1}'), false)").unwrap(), json!({"b": 0, "c": 1}));
        assert_eq!(s.value("States.Hash('input data', 'SHA-1')").unwrap(), json!("aaff4a450a104cd177d28d18d74485e8cae074b7"));
        assert!(valid_call("States.UUID()") && !valid_call("States.Nope()") && !valid_call("States.UUID") && valid_path("$x.y[0]") && !valid_path("$.a["));
    }
}
