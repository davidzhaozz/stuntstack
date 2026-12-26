//! Templates: reading JSON and YAML, parameters, conditions and the functions such as `Ref` and `Fn::Sub`.
use base64::{Engine, prelude::BASE64_STANDARD as B64};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

pub type Result<T> = std::result::Result<T, String>;

pub fn read(text: &str) -> Result<Value> {
    let v = match text.trim_start().starts_with('{') {
        true => serde_json::from_str(text).map_err(|e| format!("Template format error: JSON not well-formed. ({e})"))?,
        false => plain(serde_yaml_ng::from_str(text).map_err(|e| format!("Template format error: YAML not well-formed. ({e})"))?)?,
    };
    if !v.is_object() {
        return Err("Template format error: unsupported structure.".into());
    }
    Ok(v)
}

/// YAML to JSON, turning `!Sub x` into `{"Fn::Sub": x}`.
fn plain(v: serde_yaml_ng::Value) -> Result<Value> {
    use serde_yaml_ng::Value as Y;
    Ok(match v {
        Y::Null => Value::Null,
        Y::Bool(b) => json!(b),
        Y::Number(n) => n.as_i64().map(|n| json!(n)).or(n.as_u64().map(|n| json!(n))).or(n.as_f64().map(|n| json!(n))).unwrap_or_default(),
        Y::String(s) => json!(s),
        Y::Sequence(a) => Value::Array(a.into_iter().map(plain).collect::<Result<_>>()?),
        Y::Mapping(m) => {
            let mut out = Map::new();
            for (k, v) in m {
                let k = match plain(k)? { Value::String(s) => s, Value::Null | Value::Array(_) | Value::Object(_) => return Err("Template format error: a key must be text".into()), x => x.to_string() };
                out.insert(k, plain(v)?);
            }
            Value::Object(out)
        }
        Y::Tagged(t) => {
            let name = t.tag.to_string();
            let name = name.trim_start_matches('!');
            let v = plain(t.value)?;
            match name {
                "Ref" | "Condition" => json!({name: v}),
                "GetAtt" => json!({"Fn::GetAtt": match v { Value::String(s) => { let (a, b) = s.split_once('.').ok_or("Template error: every Fn::GetAtt object requires two non-empty parameters, the resource name and the resource attribute")?; json!([a, b]) } v => v }}),
                n => json!({format!("Fn::{n}"): v}),
            }
        }
    })
}

/// The name of the function an object stands for, and its argument.
pub fn function(v: &Value) -> Option<(&str, &Value)> {
    let o = v.as_object().filter(|o| o.len() == 1)?;
    let (k, a) = o.iter().next()?;
    (k == "Ref" || k == "Condition" || k.starts_with("Fn::")).then_some((k, a))
}

/// Text as CloudFormation writes it: numbers and true/false become words.
pub fn text(v: &Value) -> Option<String> {
    match v { Value::String(s) => Some(s.clone()), Value::Number(_) | Value::Bool(_) => Some(v.to_string()), _ => None }
}

#[derive(Default, Clone)]
pub struct Context {
    /// Parameters and names such as `AWS::Region`.
    pub names: Map<String, Value>,
    pub conditions: Map<String, Value>,
    pub mappings: Value,
    /// Resources that exist: `{"id": ..., "attrs": {...}, "type": ...}` by logical name.
    pub resources: Map<String, Value>,
    pub exports: Map<String, Value>,
    /// The port of this emulator, for the addresses of APIs.
    pub port: String,
    /// For comparing with what exists: things that do not exist yet get a stand-in.
    pub loose: bool,
}

impl Context {
    /// Works out a value. Nothing comes back for `AWS::NoValue`.
    pub fn resolve(&self, v: &Value) -> Result<Option<Value>> {
        if let Some((f, a)) = function(v) && !(f == "Condition" && !a.is_string()) {
            return self.call(f, a);
        }
        Ok(Some(match v {
            Value::Object(o) => {
                let mut out = Map::new();
                for (k, v) in o {
                    if let Some(v) = self.resolve(v)? {
                        out.insert(k.clone(), v);
                    }
                }
                Value::Object(out)
            }
            Value::Array(a) => Value::Array(a.iter().map(|v| self.resolve(v)).collect::<Result<Vec<_>>>()?.into_iter().flatten().collect()),
            v => v.clone(),
        }))
    }

    /// Templates build the address of an API from its ID. On AWS's own domain it would lead to AWS, so it becomes the local one.
    fn here(&self, text: String) -> String {
        if !text.contains(".execute-api.") { return text }
        let find = regex_lite::Regex::new(r"(https|wss)://([a-z0-9]+)\.execute-api\.([a-z0-9-]+)\.amazonaws\.com").unwrap();
        find.replace_all(&text, |c: &regex_lite::Captures| format!("{}://{}.execute-api.{}.localhost:{}", if &c[1] == "wss" { "ws" } else { "http" }, &c[2], &c[3], self.port)).into_owned()
    }

    fn some(&self, v: &Value) -> Result<Value> {
        Ok(self.resolve(v)?.unwrap_or_default())
    }
    fn word(&self, v: &Value, f: &str) -> Result<String> {
        text(&self.some(v)?).ok_or_else(|| format!("Template error: {f} needs text here"))
    }
    fn items(&self, v: &Value, f: &str) -> Result<Vec<Value>> {
        match self.some(v)? {
            Value::Array(a) => Ok(a),
            // A parameter that is a list, or a stand-in for one.
            Value::String(s) if self.loose => Ok(vec![json!(s)]),
            _ => Err(format!("Template error: {f} needs a list here")),
        }
    }

    pub fn reference(&self, name: &str) -> Result<Option<Value>> {
        if name == "AWS::NoValue" {
            return Ok(None);
        }
        if let Some(v) = self.names.get(name) {
            return Ok(Some(v.clone()));
        }
        match self.resources.get(name) {
            Some(r) => Ok(Some(r["id"].clone())),
            None if self.loose => Ok(Some(json!(format!("<new {name}>")))),
            None => Err(format!("Template format error: Unresolved resource dependencies [{name}] in the Resources block of the template")),
        }
    }

    pub fn attribute(&self, name: &str, attr: &str) -> Result<Value> {
        let Some(r) = self.resources.get(name) else {
            return if self.loose { Ok(json!(format!("<new {name}.{attr}>"))) } else { Err(format!("Template error: instance of Fn::GetAtt references undefined resource {name}")) };
        };
        let flat = &r["attrs"][attr];
        let found = if flat.is_null() { attr.split('.').fold(&r["attrs"], |v, k| &v[k]) } else { flat };
        if found.is_null() {
            return Err(format!("Template error: resource {name} of type {} has no attribute {attr} in this emulator", r["type"].as_str().unwrap_or("")));
        }
        Ok(found.clone())
    }

    fn sub(&self, a: &Value) -> Result<Value> {
        let (pattern, own) = match a {
            Value::String(s) => (s.as_str(), Value::Null),
            Value::Array(x) if x.len() == 2 && x[0].is_string() => (x[0].as_str().unwrap(), self.some(&x[1])?),
            _ => return Err("Template error: One or more Fn::Sub intrinsic functions don't specify expected arguments. Specify a string as first argument, and an optional second argument to specify a mapping of values to replace in the string".into()),
        };
        let mut out = String::new();
        for piece in pieces(pattern) {
            match piece {
                Piece::Text(t) => out.push_str(t),
                Piece::Name(n) => {
                    let v = if !own[n].is_null() { own[n].clone() } else if let Some((r, a)) = n.split_once('.') { self.attribute(r, a)? } else { self.reference(n)?.unwrap_or(json!("")) };
                    out.push_str(&text(&v).or_else(|| v.as_array().map(|a| a.iter().filter_map(text).collect::<Vec<_>>().join(","))).ok_or_else(|| format!("Template error: ${{{n}}} in Fn::Sub is not text"))?);
                }
            }
        }
        Ok(json!(self.here(out)))
    }

    fn call(&self, f: &str, a: &Value) -> Result<Option<Value>> {
        let args = |n: usize| a.as_array().filter(|x| x.len() == n).ok_or_else(|| format!("Template error: {f} needs a list of {n} values"));
        Ok(Some(match f {
            "Ref" => return self.reference(a.as_str().ok_or("Template format error: every Ref object must have a single String value.")?),
            "Condition" => json!(self.condition(a)?),
            "Fn::GetAtt" => {
                let (r, at) = match a {
                    Value::String(s) => s.split_once('.').map(|(a, b)| (a.to_string(), b.to_string())),
                    Value::Array(x) if x.len() >= 2 => Some((self.word(&x[0], f)?, x[1..].iter().map(|v| self.word(v, f)).collect::<Result<Vec<_>>>()?.join("."))),
                    _ => None,
                }.ok_or("Template error: every Fn::GetAtt object requires two non-empty parameters, the resource name and the resource attribute")?;
                self.attribute(&r, &at)?
            }
            "Fn::Sub" => self.sub(a)?,
            "Fn::Join" => {
                let x = args(2)?;
                let parts: Vec<String> = self.items(&x[1], f)?.iter().map(|v| text(v).ok_or_else(|| "Template error: every Fn::Join object requires two parameters, (1) a string delimiter and (2) a list of strings to be joined or a function that returns a list of strings".to_string())).collect::<Result<_>>()?;
                json!(self.here(parts.join(&self.word(&x[0], f)?)))
            }
            "Fn::Split" => { let x = args(2)?; let by = self.word(&x[0], f)?; json!(self.word(&x[1], f)?.split(by.as_str()).collect::<Vec<_>>()) }
            "Fn::Select" => {
                let x = args(2)?;
                let n: usize = self.word(&x[0], f)?.parse().map_err(|_| "Template error: Fn::Select requires a number first")?;
                let all = self.items(&x[1], f)?;
                match all.get(n) {
                    Some(v) => v.clone(),
                    None if self.loose => json!(format!("<{n} of {}>", json!(all))),
                    None => return Err(format!("Template error: Fn::Select cannot select nonexistent value at index {n}")),
                }
            }
            "Fn::If" => {
                let x = args(3)?;
                return self.resolve(&x[if self.known(x[0].as_str().unwrap_or(""))? { 1 } else { 2 }]);
            }
            "Fn::FindInMap" => {
                let x = a.as_array().filter(|x| x.len() == 3 || x.len() == 4).ok_or("Template error: every Fn::FindInMap object requires three parameters, the map name, map key and the attribute for return value")?;
                let (m, k, n) = (self.word(&x[0], f)?, self.word(&x[1], f)?, self.word(&x[2], f)?);
                let v = &self.mappings[&m][&k][&n];
                match (v.is_null(), x.get(3)) {
                    (false, _) => v.clone(),
                    (true, Some(d)) if !d["DefaultValue"].is_null() => self.some(&d["DefaultValue"])?,
                    _ => return Err(format!("Template error: Unable to get mapping for {m}::{k}::{n}")),
                }
            }
            "Fn::ImportValue" => {
                let n = self.word(a, f)?;
                self.exports.get(&n).cloned().ok_or_else(|| format!("No export named {n} found."))?
            }
            "Fn::Base64" => json!(B64.encode(self.word(a, f)?)),
            "Fn::GetAZs" => {
                let r = self.some(a)?;
                let r = r.as_str().filter(|r| !r.is_empty()).or(self.names["AWS::Region"].as_str()).unwrap_or("us-east-1");
                json!(["a", "b", "c"].map(|z| format!("{r}{z}")))
            }
            "Fn::Cidr" => {
                let x = a.as_array().filter(|x| x.len() >= 2).ok_or("Template error: Fn::Cidr needs an address block and a count")?;
                cidr(&self.word(&x[0], f)?, self.word(&x[1], f)?.parse().map_err(|_| "Template error: Fn::Cidr needs a count")?, x.get(2).map(|v| self.word(v, f)).transpose()?.map_or(Ok(8), |b| b.parse()).map_err(|_| "Template error: Fn::Cidr needs a number of bits")?)?
            }
            "Fn::Length" => json!(self.items(a, f)?.len()),
            "Fn::ToJsonString" => json!(self.some(a)?.to_string()),
            "Fn::Equals" | "Fn::And" | "Fn::Or" | "Fn::Not" | "Fn::Contains" => json!(self.condition(&json!({f: a}))?),
            f => return Err(format!("Template error: the function {f} is not implemented by this emulator yet")),
        }))
    }

    fn known(&self, name: &str) -> Result<bool> {
        self.conditions.get(name).and_then(Value::as_bool).ok_or_else(|| format!("Template format error: Unresolved condition dependency {name} in the Conditions block of the template"))
    }

    pub fn condition(&self, v: &Value) -> Result<bool> {
        let Some((f, a)) = function(v) else {
            return match v { Value::Bool(b) => Ok(*b), Value::String(s) if s == "true" || s == "false" => Ok(s == "true"), _ => Err("Template format error: Conditions can only be boolean operations on parameters and other conditions".into()) };
        };
        let all = || a.as_array().ok_or_else(|| format!("Template error: {f} needs a list"));
        Ok(match f {
            "Condition" => self.known(a.as_str().unwrap_or(""))?,
            "Fn::Equals" => {
                let x = all()?;
                if x.len() != 2 { return Err("Template error: every Fn::Equals object requires a list of 2 string parameters.".into()) }
                let (l, r) = (self.some(&x[0])?, self.some(&x[1])?);
                text(&l).zip(text(&r)).map_or(l == r, |(l, r)| l == r)
            }
            "Fn::And" => all()?.iter().map(|c| self.condition(c)).collect::<Result<Vec<_>>>()?.into_iter().all(|b| b),
            "Fn::Or" => all()?.iter().map(|c| self.condition(c)).collect::<Result<Vec<_>>>()?.into_iter().any(|b| b),
            "Fn::Not" => !self.condition(all()?.first().unwrap_or(&Value::Null))?,
            "Fn::Contains" => {
                let x = all()?;
                let (list, one) = (self.items(&x[0], f)?, self.some(x.get(1).unwrap_or(&Value::Null))?);
                list.iter().any(|v| text(v) == text(&one))
            }
            f => return Err(format!("Template error: {f} cannot be used in a condition here")),
        })
    }

    /// Works out every condition, whatever order they are written in.
    pub fn set_conditions(&mut self, all: &Value) -> Result<()> {
        let mut left: Vec<(&String, &Value)> = all.as_object().into_iter().flatten().collect();
        while !left.is_empty() {
            let before = left.len();
            let mut last = String::new();
            let mut next = vec![];
            for (k, v) in left {
                match self.condition(v) {
                    Ok(b) => { self.conditions.insert(k.clone(), json!(b)); }
                    Err(e) => { last = e; next.push((k, v)); }
                }
            }
            if next.len() == before {
                return Err(last);
            }
            left = next;
        }
        Ok(())
    }

    /// Chooses the branches of `Fn::If`, so that what is left shows what is really used.
    pub fn choose(&self, v: &Value) -> Result<Value> {
        Ok(match v {
            Value::Object(_) if function(v).is_some_and(|f| f.0 == "Fn::If") => {
                let x = function(v).unwrap().1.as_array().filter(|x| x.len() == 3).ok_or("Template error: Fn::If requires a list argument with three parameters")?;
                self.choose(&x[if self.known(x[0].as_str().unwrap_or(""))? { 1 } else { 2 }])?
            }
            Value::Object(o) => Value::Object(o.iter().map(|(k, v)| Ok((k.clone(), self.choose(v)?))).collect::<Result<_>>()?),
            Value::Array(a) => Value::Array(a.iter().map(|v| self.choose(v)).collect::<Result<_>>()?),
            v => v.clone(),
        })
    }
}

enum Piece<'a> { Text(&'a str), Name(&'a str) }

/// Splits `a ${B} c`. `${!Literal}` stays as text, without the exclamation mark.
fn pieces(mut s: &str) -> Vec<Piece<'_>> {
    let mut out = vec![];
    while let Some(i) = s.find("${") {
        let Some(end) = s[i..].find('}').map(|e| e + i) else { break };
        out.push(Piece::Text(&s[..i]));
        match s[i + 2..end].strip_prefix('!') {
            Some(literal) => out.extend([Piece::Text("${"), Piece::Text(literal), Piece::Text("}")]),
            None => out.push(Piece::Name(s[i + 2..end].trim())),
        }
        s = &s[end + 1..];
    }
    out.push(Piece::Text(s));
    out
}

/// The logical names a value refers to.
pub fn names(v: &Value, out: &mut BTreeSet<String>) {
    match (function(v), v) {
        (Some(("Ref", Value::String(s))), _) => { out.insert(s.clone()); }
        (Some(("Fn::GetAtt", Value::String(s))), _) => { out.insert(s.split('.').next().unwrap_or("").into()); }
        (Some(("Fn::GetAtt", Value::Array(a))), _) if a.first().is_some_and(Value::is_string) => { out.insert(a[0].as_str().unwrap().into()); a[1..].iter().for_each(|v| names(v, out)); }
        (Some(("Fn::Sub", a)), _) => {
            let (s, own) = match a { Value::Array(x) if x.len() == 2 => (x[0].as_str().unwrap_or(""), x[1].clone()), a => (a.as_str().unwrap_or(""), Value::Null) };
            for p in pieces(s) {
                if let Piece::Name(n) = p && own[n].is_null() { out.insert(n.split('.').next().unwrap_or("").into()); }
            }
            names(&own, out);
        }
        (_, Value::Object(o)) => o.values().for_each(|v| names(v, out)),
        (_, Value::Array(a)) => a.iter().for_each(|v| names(v, out)),
        _ => {}
    }
}

fn cidr(block: &str, count: usize, bits: u32) -> Result<Value> {
    let bad = || format!("Template error: Fn::Cidr cannot split {block} into {count} blocks with {bits} bits each");
    let (ip, size) = block.split_once('/').ok_or_else(bad)?;
    let (ip, size): (std::net::Ipv4Addr, u32) = (ip.parse().map_err(|_| bad())?, size.parse().map_err(|_| bad())?);
    if bits > 32 || size > 32 - bits || count == 0 || count > 256 || (count as u64) << bits > 1u64 << (32 - size) {
        return Err(bad());
    }
    let start = u64::from(u32::from(ip)) & !((1u64 << (32 - size)) - 1);
    Ok((0..count as u64).map(|i| json!(format!("{}/{}", std::net::Ipv4Addr::from((start + (i << bits)) as u32), 32 - bits))).collect())
}

/// Checks one parameter and gives it its type.
pub fn parameter(name: &str, about: &Value, given: &str) -> Result<Value> {
    let kind = about["Type"].as_str().unwrap_or("String");
    let kind = kind.strip_prefix("AWS::SSM::Parameter::Value<").and_then(|k| k.strip_suffix('>')).unwrap_or(kind);
    let list = kind == "CommaDelimitedList" || kind.starts_with("List<");
    let parts: Vec<&str> = if !list { vec![given] } else if given.is_empty() { vec![] } else { given.split(',').map(str::trim).collect() };
    let why = |rule: String| Err(match about["ConstraintDescription"].as_str() { Some(d) => format!("Parameter {name} failed to satisfy constraint: {d}"), None => rule });
    let limit = |k: &str| text(&about[k]).and_then(|v| v.parse::<f64>().ok());
    for p in &parts {
        if about["AllowedValues"].as_array().is_some_and(|a| !a.iter().any(|v| text(v).as_deref() == Some(p))) {
            return why(format!("Parameter '{name}' must be one of AllowedValues"));
        }
        if about["AllowedPattern"].as_str().and_then(|r| regex_lite::Regex::new(&format!("^(?:{r})$")).ok()).is_some_and(|r| !r.is_match(p)) {
            return why(format!("Parameter '{name}' must match pattern {}", about["AllowedPattern"].as_str().unwrap_or("")));
        }
        let long = p.chars().count() as f64;
        if limit("MinLength").is_some_and(|n| long < n) || limit("MaxLength").is_some_and(|n| long > n) {
            return why(format!("Parameter '{name}' must contain between {} and {} characters", limit("MinLength").unwrap_or(0.0), limit("MaxLength").unwrap_or(4096.0)));
        }
        if kind.contains("Number") {
            let Ok(n) = p.parse::<f64>() else { return why(format!("Parameter '{name}' must be a number")) };
            if limit("MinValue").is_some_and(|m| n < m) || limit("MaxValue").is_some_and(|m| n > m) {
                return why(format!("Parameter '{name}' must be a number between {} and {}", about["MinValue"], about["MaxValue"]));
            }
        }
    }
    Ok(if list { json!(parts) } else { json!(given) })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ctx() -> Context {
        let mut c = Context { mappings: json!({"M": {"us-east-1": {"size": 5}}}), ..Default::default() };
        c.names.insert("AWS::Region".into(), json!("us-east-1"));
        c.names.insert("Stage".into(), json!("prod"));
        c.names.insert("List".into(), json!(["a", "b"]));
        c.resources.insert("Q".into(), json!({"id": "url", "type": "AWS::SQS::Queue", "attrs": {"Arn": "arn:q", "Outputs.X": "out"}}));
        c.exports.insert("shared".into(), json!("v"));
        c
    }
    #[test]
    fn yaml_tags_and_functions() {
        let v = read("A: !Sub '${Stage}-${Q.Arn}-${!Keep}'\nB: !GetAtt Q.Outputs.X\nC: !Join ['-', [x, !Ref Stage]]\nD: !If [Yes1, 1, !Ref AWS::NoValue]\nE: !If [No1, 1, !Ref AWS::NoValue]\nF: !Select [1, !Ref List]\nG: !FindInMap [M, !Ref AWS::Region, size]\nH: !ImportValue shared\nI: 2012-10-17\nJ: {Fn::Cidr: [10.0.0.0/16, 2, 8]}\nK: !Sub ['${v}${Q}', {v: 1}]\n").unwrap();
        let mut c = ctx();
        c.set_conditions(&json!({"No1": {"Fn::Not": [{"Condition": "Yes1"}]}, "Yes1": {"Fn::Equals": [{"Ref": "Stage"}, "prod"]}})).unwrap();
        assert_eq!(c.resolve(&v).unwrap().unwrap(), json!({"A": "prod-arn:q-${Keep}", "B": "out", "C": "x-prod", "D": 1, "F": "b", "G": 5, "H": "v", "I": "2012-10-17", "J": ["10.0.0.0/24", "10.0.1.0/24"], "K": "1url"}));
        c.port = "4566".into();
        assert_eq!(c.resolve(&json!({"Fn::Sub": "https://abc1.execute-api.${AWS::Region}.amazonaws.com/x arn:aws:execute-api:${AWS::Region}:1:abc1"})).unwrap().unwrap(), "http://abc1.execute-api.us-east-1.localhost:4566/x arn:aws:execute-api:us-east-1:1:abc1");
        assert!(c.resolve(&json!({"Ref": "Nope"})).unwrap_err().contains("[Nope]"));
        assert!(c.resolve(&json!({"Fn::GetAtt": ["Q", "Zip"]})).unwrap_err().contains("no attribute Zip"));
        assert!(read("a: [").is_err() && read("just text").is_err());
    }
    #[test]
    fn what_a_value_refers_to() {
        let mut n = BTreeSet::new();
        names(&json!([{"Ref": "A"}, {"Fn::GetAtt": ["B", "Arn"]}, {"Fn::Sub": ["${C.Arn}${own}${!D}", {"own": {"Ref": "E"}}]}]), &mut n);
        assert_eq!(n.into_iter().collect::<Vec<_>>(), ["A", "B", "C", "E"]);
    }
    #[test]
    fn parameters() {
        assert_eq!(parameter("P", &json!({"Type": "CommaDelimitedList"}), "a, b").unwrap(), json!(["a", "b"]));
        assert!(parameter("P", &json!({"Type": "Number", "MaxValue": 3}), "4").is_err());
        assert!(parameter("P", &json!({"AllowedValues": ["x", 1]}), "1").is_ok());
        assert!(parameter("P", &json!({"AllowedPattern": "[a-z]+"}), "a1").is_err());
        assert!(cidr("10.0.0.0/24", 3, 7).is_err());
    }
}
