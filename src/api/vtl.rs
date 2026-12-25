//! Mapping templates: the part of the Velocity Template Language that API Gateway supports.
use crate::{jsonpath::Path, util::{url_decode, url_encode}};
use base64::{Engine, prelude::BASE64_STANDARD as B64};
use serde_json::{Map, Value, json};

type Res<T> = Result<T, String>;

pub struct Vtl {
    /// `$context`, `$stageVariables` and whatever `#set` makes.
    pub vars: Map<String, Value>,
    pub body: String,
    /// `{"path": {}, "querystring": {}, "header": {}}`
    pub params: Value,
    steps: usize,
}

#[derive(Debug, Clone)]
enum Node {
    Text(String),
    Show(Expr, String, bool),
    Set(Expr, Expr),
    If(Vec<(Option<Expr>, Vec<Node>)>),
    Each(String, Expr, Vec<Node>),
    Stop,
}

#[derive(Debug, Clone)]
enum Expr {
    Is(Value),
    /// A string whose references are filled in.
    Fill(Vec<Node>),
    List(Vec<Expr>),
    Map(Vec<(Expr, Expr)>),
    Ref(String, Vec<Part>),
    Not(Box<Expr>),
    Op(Box<Expr>, String, Box<Expr>),
    Range(Box<Expr>, Box<Expr>),
}

#[derive(Debug, Clone)]
enum Part {
    Name(String),
    Call(String, Vec<Expr>),
    At(Expr),
}

struct Reader<'a> {
    t: &'a [char],
    at: usize,
    deep: usize,
}

impl Reader<'_> {
    fn peek(&self) -> Option<char> { self.t.get(self.at).copied() }
    fn next_is(&self, s: &str) -> bool { s.chars().enumerate().all(|(i, c)| self.t.get(self.at + i) == Some(&c)) }
    fn eat(&mut self, s: &str) -> bool {
        let ok = self.next_is(s);
        if ok { self.at += s.chars().count() }
        ok
    }
    fn space(&mut self) { while self.peek().is_some_and(char::is_whitespace) { self.at += 1 } }
    fn want(&mut self, s: &str) -> Res<()> {
        self.space();
        if self.eat(s) { Ok(()) } else { Err(format!("expected {s} at character {} of the template", self.at)) }
    }
    fn word(&mut self) -> String {
        let from = self.at.min(self.t.len());
        self.at = from;
        while self.peek().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-' && self.t.get(self.at + 1).is_some_and(|n| n.is_alphanumeric())) { self.at += 1 }
        self.t[from..self.at].iter().collect()
    }
    /// After a directive that stands on its own line, the rest of that line disappears.
    fn line(&mut self) {
        let mut i = self.at;
        while self.t.get(i).is_some_and(|c| *c == ' ' || *c == '\t' || *c == '\r') { i += 1 }
        if self.t.get(i) == Some(&'\n') { self.at = i + 1 }
    }

    fn nodes(&mut self, inside: bool) -> Res<Vec<Node>> {
        self.deep += 1;
        if self.deep > 60 { return Err("the template is nested too deeply".into()) }
        let mut out = vec![];
        let mut text = String::new();
        macro_rules! push { ($n:expr) => {{ if !text.is_empty() { out.push(Node::Text(std::mem::take(&mut text))) } let n = $n; out.push(n); }} }
        while let Some(c) = self.peek() {
            if c == '\\' && matches!(self.t.get(self.at + 1), Some('$' | '#')) {
                text.push(self.t[self.at + 1]);
                self.at += 2;
            } else if self.eat("##") {
                while self.peek().is_some_and(|c| c != '\n') { self.at += 1 }
                self.at += 1;
            } else if self.eat("#*") {
                while self.at < self.t.len() && !self.eat("*#") { self.at += 1 }
            } else if c == '#' {
                let from = self.at;
                self.at += 1;
                let braces = self.eat("{");
                let w = self.word();
                if braces { self.eat("}"); }
                match w.as_str() {
                    "end" | "else" | "elseif" if inside => { self.at = from; break }
                    "set" => {
                        self.want("(")?;
                        self.space();
                        let to = self.reference()?.0;
                        self.want("=")?;
                        let v = self.expr()?;
                        self.want(")")?;
                        self.line();
                        push!(Node::Set(to, v));
                    }
                    "if" => {
                        let mut arms = vec![];
                        self.want("(")?;
                        let mut test = Some(self.expr()?);
                        self.want(")")?;
                        loop {
                            self.line();
                            let body = self.nodes(true)?;
                            arms.push((test.take(), body));
                            self.at += 1;
                            let braces = self.eat("{");
                            let w = self.word();
                            if braces { self.eat("}"); }
                            match w.as_str() {
                                "elseif" => { self.want("(")?; test = Some(self.expr()?); self.want(")")? }
                                "else" => {}
                                "end" => break,
                                _ => return Err("#if has no #end".into()),
                            }
                        }
                        self.line();
                        push!(Node::If(arms));
                    }
                    "foreach" => {
                        self.want("(")?;
                        self.space();
                        let Expr::Ref(name, _) = self.reference()?.0 else { return Err("#foreach needs a variable".into()) };
                        self.want("in")?;
                        let over = self.expr()?;
                        self.want(")")?;
                        self.line();
                        let body = self.nodes(true)?;
                        self.at += 1;
                        if self.word() != "end" { return Err("#foreach has no #end".into()) }
                        self.line();
                        push!(Node::Each(name, over, body));
                    }
                    "stop" => push!(Node::Stop),
                    _ => { self.at = from + 1; text.push('#') }
                }
            } else if c == '$' && self.t.get(self.at + 1).is_some_and(|n| n.is_alphabetic() || matches!(n, '!' | '{' | '_')) {
                let from = self.at;
                match self.reference() {
                    Ok((e, quiet)) => push!(Node::Show(e, self.t[from..self.at].iter().collect(), quiet)),
                    Err(_) => { self.at = from + 1; text.push('$') }
                }
            } else {
                text.push(c);
                self.at += 1;
            }
        }
        if !text.is_empty() { out.push(Node::Text(text)) }
        self.deep -= 1;
        Ok(out)
    }

    fn reference(&mut self) -> Res<(Expr, bool)> {
        self.want("$")?;
        let quiet = self.eat("!");
        let braces = self.eat("{");
        let name = self.word();
        if name.is_empty() { return Err("a reference needs a name".into()) }
        let mut parts = vec![];
        loop {
            if self.peek() == Some('.') && self.t.get(self.at + 1).is_some_and(|c| c.is_alphabetic() || *c == '_') {
                self.at += 1;
                let w = self.word();
                if self.eat("(") { parts.push(Part::Call(w, self.list(")")?)) } else { parts.push(Part::Name(w)) }
            } else if self.eat("[") {
                parts.push(Part::At(self.expr()?));
                self.want("]")?;
            } else { break }
        }
        if braces { self.want("}")? }
        Ok((Expr::Ref(name, parts), quiet))
    }
    fn list(&mut self, end: &str) -> Res<Vec<Expr>> {
        let mut out = vec![];
        self.space();
        if self.eat(end) { return Ok(out) }
        loop {
            out.push(self.expr()?);
            self.space();
            if self.eat(end) { return Ok(out) }
            self.want(",")?;
        }
    }

    fn expr(&mut self) -> Res<Expr> { self.level(0) }
    fn level(&mut self, n: usize) -> Res<Expr> {
        const LEVELS: &[&[&str]] = &[&["||", "or "], &["&&", "and "], &["==", "!=", "eq ", "ne "], &["<=", ">=", "<", ">", "lt ", "gt ", "le ", "ge "], &["+", "-"], &["*", "/", "%"]];
        self.deep += 1;
        if self.deep > 400 { return Err("the expression is nested too deeply".into()) }
        let Some(ops) = LEVELS.get(n) else { let r = self.one(); self.deep -= 1; return r };
        let mut left = self.level(n + 1)?;
        loop {
            self.space();
            let Some(op) = ops.iter().find(|o| self.next_is(o)) else { break };
            self.eat(op);
            let name = match op.trim() { "or" => "||", "and" => "&&", "eq" => "==", "ne" => "!=", "lt" => "<", "gt" => ">", "le" => "<=", "ge" => ">=", o => o };
            left = Expr::Op(Box::new(left), name.into(), Box::new(self.level(n + 1)?));
        }
        self.deep -= 1;
        Ok(left)
    }
    fn one(&mut self) -> Res<Expr> {
        self.space();
        match self.peek().ok_or("the template ends too early")? {
            '!' => { self.at += 1; Ok(Expr::Not(Box::new(self.one()?))) }
            '(' => { self.at += 1; let e = self.expr()?; self.want(")")?; Ok(e) }
            '$' => self.reference().map(|r| r.0),
            q @ ('"' | '\'') => {
                self.at += 1;
                let from = self.at;
                loop {
                    match self.peek().ok_or("a quote is missing")? {
                        c if c == q => if self.t.get(self.at + 1) == Some(&q) { self.at += 1 } else { break },
                        _ => {}
                    }
                    self.at += 1;
                }
                let s: String = self.t[from..self.at].iter().collect::<String>().replace(&format!("{q}{q}"), &q.to_string());
                self.at += 1;
                if q == '\'' || !s.contains(['$', '#']) { return Ok(Expr::Is(json!(s))) }
                let t: Vec<char> = s.chars().collect();
                Ok(Expr::Fill(Reader { t: &t, at: 0, deep: self.deep }.nodes(false)?))
            }
            '[' => {
                self.at += 1;
                self.space();
                if self.eat("]") { return Ok(Expr::List(vec![])) }
                let first = self.expr()?;
                self.space();
                if self.eat("..") { let to = self.expr()?; self.want("]")?; return Ok(Expr::Range(Box::new(first), Box::new(to))) }
                let mut all = vec![first];
                if self.eat(",") { all.extend(self.list("]")?) } else { self.want("]")? }
                Ok(Expr::List(all))
            }
            '{' => {
                self.at += 1;
                let mut all = vec![];
                loop {
                    self.space();
                    if self.eat("}") { return Ok(Expr::Map(all)) }
                    let k = self.expr()?;
                    self.want(":")?;
                    all.push((k, self.expr()?));
                    self.space();
                    self.eat(",");
                }
            }
            c if c.is_ascii_digit() || c == '-' => {
                let from = self.at;
                self.at += 1;
                while self.peek().is_some_and(|c| c.is_ascii_digit()) || (self.peek() == Some('.') && self.t.get(self.at + 1).is_some_and(char::is_ascii_digit)) { self.at += 1 }
                serde_json::from_str(&self.t[from..self.at].iter().collect::<String>()).map(Expr::Is).map_err(|_| "a number is not valid".into())
            }
            _ => match self.word().as_str() {
                "true" => Ok(Expr::Is(json!(true))),
                "false" => Ok(Expr::Is(json!(false))),
                "null" => Ok(Expr::Is(Value::Null)),
                w => Err(format!("the template has an unexpected {w:?} at character {}", self.at)),
            },
        }
    }
}

fn show(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        // Velocity prints maps and lists the way Java does, not as JSON.
        Value::Object(o) => format!("{{{}}}", o.iter().map(|(k, v)| format!("{k}={}", show(v))).collect::<Vec<_>>().join(", ")),
        Value::Array(a) => format!("[{}]", a.iter().map(show).collect::<Vec<_>>().join(", ")),
        v => v.to_string(),
    }
}
fn truth(v: &Value) -> bool { !matches!(v, Value::Null | Value::Bool(false)) }

pub fn escape_js(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '"' => out += "\\\"", '\'' => out += "\\'", '\\' => out += "\\\\", '/' => out += "\\/", '\n' => out += "\\n", '\r' => out += "\\r", '\t' => out += "\\t",
            c if (c as u32) < 32 || (c as u32) > 126 => c.encode_utf16(&mut [0; 2]).iter().for_each(|u| out += &format!("\\u{u:04X}")),
            c => out.push(c),
        }
    }
    out
}

impl Vtl {
    pub fn new(body: String, params: Value, context: Value, stage: Value) -> Vtl {
        let vars = json!({"context": context, "stageVariables": stage}).as_object().unwrap().clone();
        Vtl { vars, body, params, steps: 0 }
    }

    pub fn render(&mut self, template: &str) -> Res<String> {
        let t: Vec<char> = template.chars().collect();
        let mut r = Reader { t: &t, at: 0, deep: 0 };
        let nodes = r.nodes(false)?;
        let mut out = String::new();
        self.run(&nodes, &mut out)?;
        Ok(out)
    }

    fn run(&mut self, nodes: &[Node], out: &mut String) -> Res<bool> {
        for n in nodes {
            self.steps += 1;
            if self.steps > 200_000 || out.len() > 10 << 20 { return Err("the template does too much work".into()) }
            match n {
                Node::Text(t) => out.push_str(t),
                Node::Show(e, raw, quiet) => match self.eval(e)? {
                    Value::Null => if !quiet { out.push_str(raw) },
                    v => out.push_str(&show(&v)),
                },
                Node::Set(to, v) => {
                    let v = self.eval(v)?;
                    let Expr::Ref(name, parts) = to else { continue };
                    let keys = parts.iter().map(|p| Ok(match p { Part::Name(n) => n.clone(), Part::At(e) => show(&self.eval(e)?), Part::Call(..) => return Err("#set cannot change the result of a call".to_string()) })).collect::<Res<Vec<_>>>()?;
                    let mut at = self.vars.entry(name.clone()).or_insert(Value::Null);
                    for k in keys {
                        if at.is_array() {
                            at = k.parse::<usize>().ok().and_then(|i| at.get_mut(i)).ok_or("#set names a list entry that does not exist")?;
                            continue;
                        }
                        if !at.is_object() { *at = json!({}) }
                        at = &mut at[k];
                    }
                    *at = v;
                }
                Node::If(arms) => for (test, body) in arms {
                    if match test { Some(t) => truth(&self.eval(t)?), None => true } {
                        if self.run(body, out)? { return Ok(true) }
                        break;
                    }
                },
                Node::Each(name, over, body) => {
                    let all = match self.eval(over)? { Value::Array(a) => a, Value::Object(o) => o.into_iter().map(|(_, v)| v).collect(), _ => vec![] };
                    let (old, outer) = (self.vars.get(name).cloned(), self.vars.get("foreach").cloned());
                    let n = all.len();
                    for (i, v) in all.into_iter().enumerate() {
                        self.vars.insert(name.clone(), v);
                        self.vars.insert("foreach".into(), json!({"index": i, "count": i + 1, "hasNext": i + 1 < n, "first": i == 0, "last": i + 1 == n}));
                        self.vars.insert("velocityCount".into(), json!(i + 1));
                        if self.run(body, out)? { return Ok(true) }
                    }
                    for (k, v) in [(name.as_str(), old), ("foreach", outer)] {
                        match v { Some(v) => drop(self.vars.insert(k.into(), v)), None => drop(self.vars.shift_remove(k)) }
                    }
                }
                Node::Stop => return Ok(true),
            }
        }
        Ok(false)
    }

    fn eval(&mut self, e: &Expr) -> Res<Value> {
        Ok(match e {
            Expr::Is(v) => v.clone(),
            Expr::Fill(n) => { let mut s = String::new(); self.run(n, &mut s)?; json!(s) }
            Expr::List(l) => Value::Array(l.iter().map(|e| self.eval(e)).collect::<Res<_>>()?),
            Expr::Map(m) => { let mut o = Map::new(); for (k, v) in m { let k = show(&self.eval(k)?); o.insert(k, self.eval(v)?); } Value::Object(o) }
            Expr::Not(e) => json!(!truth(&self.eval(e)?)),
            Expr::Range(a, b) => {
                let (a, b) = (self.eval(a)?.as_i64().unwrap_or(0), self.eval(b)?.as_i64().unwrap_or(0));
                if a.abs_diff(b) > 10_000 { return Err("the range is too long".into()) }
                if a <= b { json!((a..=b).collect::<Vec<_>>()) } else { json!((b..=a).rev().collect::<Vec<_>>()) }
            }
            Expr::Op(a, op, b) => {
                let a = self.eval(a)?;
                if op == "&&" { return Ok(json!(truth(&a) && truth(&self.eval(b)?))) }
                if op == "||" { return Ok(json!(truth(&a) || truth(&self.eval(b)?))) }
                let b = self.eval(b)?;
                let numbers = a.as_f64().zip(b.as_f64());
                let same = numbers.map_or_else(|| a == b || (a.is_string() != b.is_string() && show(&a) == show(&b)), |(a, b)| a == b);
                match (op.as_str(), numbers) {
                    ("==", _) => json!(same),
                    ("!=", _) => json!(!same),
                    ("+", None) => json!(show(&a) + &show(&b)),
                    ("<", Some((a, b))) => json!(a < b),
                    (">", Some((a, b))) => json!(a > b),
                    ("<=", Some((a, b))) => json!(a <= b),
                    (">=", Some((a, b))) => json!(a >= b),
                    (_, Some((x, y))) => if let (Some(a), Some(b)) = (a.as_i64(), b.as_i64()) {
                        match op.as_str() { "+" => json!(a.wrapping_add(b)), "-" => json!(a.wrapping_sub(b)), "*" => json!(a.wrapping_mul(b)), "/" => json!(a.checked_div(b)), _ => json!(a.checked_rem(b)) }
                    } else { match op.as_str() { "+" => json!(x + y), "-" => json!(x - y), "*" => json!(x * y), "/" => json!(x / y), _ => json!(x % y) } },
                    _ => Value::Null,
                }
            }
            Expr::Ref(name, parts) => {
                let mut rest = parts.iter();
                let mut at = match name.as_str() {
                    "input" => match rest.next() {
                        Some(Part::Name(n)) if n == "body" => json!(self.body),
                        Some(Part::Call(n, a)) => {
                            let a = a.iter().map(|e| self.eval(e)).collect::<Res<Vec<_>>>()?;
                            let arg = a.first().map(show);
                            match (n.as_str(), arg) {
                                ("params", None) => self.params.clone(),
                                ("params", Some(k)) => ["path", "querystring", "header"].iter().map(|w| {
                                    let o = self.params[*w].as_object();
                                    o.and_then(|o| o.iter().find(|(n, _)| if *w == "header" { n.eq_ignore_ascii_case(&k) } else { **n == k })).map_or(Value::Null, |x| x.1.clone())
                                }).find(|v| !v.is_null()).unwrap_or(json!("")),
                                (m @ ("path" | "json"), Some(p)) => {
                                    let body: Value = if self.body.is_empty() { json!({}) } else { serde_json::from_str(&self.body).map_err(|_| "the request body is not JSON")? };
                                    let v = Path::parse(&p).ok_or(format!("{p} is not a valid JSONPath"))?.get(&body);
                                    if m == "json" { json!(v.map_or("\"\"".into(), |v| v.to_string())) } else { v.unwrap_or(json!("")) }
                                }
                                (m, _) => return Err(format!("$input.{m} does not exist")),
                            }
                        }
                        _ => return Err("$input needs a function or .body".into()),
                    },
                    "util" => match rest.next() {
                        Some(Part::Call(n, a)) => {
                            let s = match a.first() { Some(e) => show(&self.eval(e)?), None => String::new() };
                            match n.as_str() {
                                "escapeJavaScript" => json!(escape_js(&s)),
                                "parseJson" => serde_json::from_str(&s).map_err(|_| "$util.parseJson was given text that is not JSON")?,
                                "urlEncode" => json!(url_encode(&s).replace('/', "%2F").replace("%20", "+")),
                                "urlDecode" => json!(url_decode(&s.replace('+', " ")).unwrap_or(s)),
                                "base64Encode" => json!(B64.encode(&s)),
                                "base64Decode" => json!(B64.decode(&s).ok().map(|b| String::from_utf8_lossy(&b).into_owned())),
                                _ => return Err(format!("$util.{n} does not exist")),
                            }
                        }
                        _ => return Err("$util needs a function".into()),
                    },
                    n => self.vars.get(n).cloned().unwrap_or(Value::Null),
                };
                // Calls that change a variable have to write it back.
                let mut trail: Vec<String> = vec![];
                for p in rest {
                    at = match p {
                        Part::Name(k) => { trail.push(k.clone()); field(&at, k) }
                        Part::At(e) => { let k = self.eval(e)?; trail.push(show(&k)); at.as_array().map_or_else(|| field(&at, &show(&k)), |a| k.as_i64().and_then(|i| a.get(usize::try_from(i).ok()?)).cloned().unwrap_or(Value::Null)) }
                        Part::Call(m, a) => {
                            let a = a.iter().map(|e| self.eval(e)).collect::<Res<Vec<_>>>()?;
                            if matches!(m.as_str(), "put" | "add" | "remove" | "addAll" | "putAll") {
                                let mut to = self.vars.get_mut(name);
                                for k in &trail { to = to.and_then(|t| if t.is_array() { k.parse::<usize>().ok().and_then(|i| t.get_mut(i)) } else { t.get_mut(k) }) }
                                let Some(to) = to else { return Ok(Value::Null) };
                                match (m.as_str(), to, &a[..]) {
                                    ("put", Value::Object(o), [k, v]) => o.insert(show(k), v.clone()).unwrap_or(Value::Null),
                                    ("add", Value::Array(l), [v]) => { l.push(v.clone()); json!(true) }
                                    ("addAll", Value::Array(l), [Value::Array(v)]) => { l.extend(v.clone()); json!(true) }
                                    ("putAll", Value::Object(o), [Value::Object(v)]) => { o.extend(v.clone()); Value::Null }
                                    ("remove", Value::Object(o), [k]) => o.shift_remove(&show(k)).unwrap_or(Value::Null),
                                    ("remove", Value::Array(l), [k]) if k.as_u64().is_some_and(|i| (i as usize) < l.len()) => l.remove(k.as_u64().unwrap() as usize),
                                    _ => Value::Null,
                                }
                            } else { method(&at, m, &a)? }
                        }
                    };
                    if at.is_null() { break }
                }
                at
            }
        })
    }
}

fn field(v: &Value, k: &str) -> Value { v.get(k).cloned().unwrap_or(Value::Null) }

fn method(v: &Value, m: &str, a: &[Value]) -> Res<Value> {
    let arg = |i: usize| a.get(i).map(show).unwrap_or_default();
    let at = |i: usize| a.get(i).and_then(Value::as_u64).unwrap_or(0) as usize;
    Ok(match (v, m) {
        (_, "toString") => json!(show(v)),
        (_, "equals") => json!(a.first() == Some(v)),
        (Value::Object(o), "size") => json!(o.len()),
        (Value::Array(l), "size") => json!(l.len()),
        (Value::Object(o), "isEmpty") => json!(o.is_empty()),
        (Value::Array(l), "isEmpty") => json!(l.is_empty()),
        (Value::Object(_), "get") => field(v, &arg(0)),
        (Value::Array(l), "get") => l.get(at(0)).cloned().unwrap_or(Value::Null),
        (Value::Object(o), "getOrDefault") => o.get(&arg(0)).cloned().unwrap_or(a.get(1).cloned().unwrap_or(Value::Null)),
        (Value::Object(o), "containsKey") => json!(o.contains_key(&arg(0))),
        (Value::Object(o), "containsValue") => json!(o.values().any(|v| Some(v) == a.first())),
        (Value::Object(o), "keySet") => json!(o.keys().collect::<Vec<_>>()),
        (Value::Object(o), "values") => json!(o.values().collect::<Vec<_>>()),
        (Value::Object(o), "entrySet") => json!(o.iter().map(|(k, v)| json!({"key": k, "value": v})).collect::<Vec<_>>()),
        (Value::Array(l), "contains") => json!(a.first().is_some_and(|x| l.contains(x))),
        (Value::Array(l), "indexOf") => json!(a.first().and_then(|x| l.iter().position(|v| v == x)).map_or(-1, |i| i as i64)),
        (Value::String(s), _) => {
            let chars = || s.chars().collect::<Vec<_>>();
            match m {
                "length" => json!(s.encode_utf16().count()),
                "isEmpty" => json!(s.is_empty()),
                "contains" => json!(s.contains(&arg(0))),
                "startsWith" => json!(s.starts_with(&arg(0))),
                "endsWith" => json!(s.ends_with(&arg(0))),
                "toLowerCase" => json!(s.to_lowercase()),
                "toUpperCase" => json!(s.to_uppercase()),
                "trim" => json!(s.trim()),
                "concat" => json!(s.clone() + &arg(0)),
                "equalsIgnoreCase" => json!(s.eq_ignore_ascii_case(&arg(0))),
                "indexOf" => json!(s.find(&arg(0)).map_or(-1, |i| s[..i].chars().count() as i64)),
                "lastIndexOf" => json!(s.rfind(&arg(0)).map_or(-1, |i| s[..i].chars().count() as i64)),
                "replace" => json!(s.replace(&arg(0), &arg(1))),
                "replaceAll" | "replaceFirst" | "matches" | "split" => {
                    let r = regex_lite::Regex::new(&arg(0)).map_err(|e| e.to_string())?;
                    match m {
                        "replaceAll" => json!(r.replace_all(s, arg(1).as_str())),
                        "replaceFirst" => json!(r.replace(s, arg(1).as_str())),
                        "matches" => json!(r.find(s).is_some_and(|m| m.len() == s.len())),
                        _ => json!(r.split(s).collect::<Vec<_>>()),
                    }
                }
                "substring" => { let c = chars(); let to = a.get(1).and_then(Value::as_u64).map_or(c.len(), |n| (n as usize).min(c.len())); json!(c[at(0).min(to)..to].iter().collect::<String>()) }
                "charAt" => json!(chars().get(at(0)).map(char::to_string)),
                _ => return Err(format!("text has no function {m}")),
            }
        }
        (Value::Number(n), "intValue" | "longValue") => json!(n.as_f64().unwrap_or(0.0) as i64),
        _ => return Err(format!("the function {m} is not supported here")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn templates() {
        let mut v = |t: &str| Vtl::new(r#"{"a":{"b":"x\"y"},"l":[1,2,3],"o":{"k":"v"}}"#.into(), json!({"path": {"id": "7"}, "querystring": {"q": "s"}, "header": {"X-A": "h"}}), json!({"requestId": "r"}), json!({"env": "dev"})).render(t);
        for (t, want) in [
            ("{\"id\": \"$input.params('id')\", \"all\": $input.json('$.a')}", r#"{"id": "7", "all": {"b":"x\"y"}}"#),
            ("$input.params().header.X-A $context.requestId ${stageVariables.env}!", "h r dev!"),
            ("#set($r = $input.path('$'))\n#foreach($n in $r.l)$n#if($foreach.hasNext),#end#end", "1,2,3"),
            ("#if($input.params('q') == \"s\" && 1 < 2)yes#else no#end", "yes"),
            ("#if(false)a#elseif(!$nothing)b#else c#end", "b"),
            ("$nothing $!nothing.", "$nothing ."),
            ("$util.escapeJavaScript($input.path('$.a.b')) $util.base64Encode(\"hi\") $util.urlEncode('a b/c')", "x\\\"y aGk= a+b%2Fc"),
            ("#set($m = {\"a\": 1})#set($m.b = \"n$m.a\")$m.put('c', 3)$m.b $m.size() $m.keySet()", "$m.put('c', 3)n1 3 [a, b, c]"),
            ("#set($x = (1 + 2) * 3)$x ## gone\nleft", "9 left"),
            ("costs $5 and #tag", "costs $5 and #tag"),
            ("#foreach($i in [1..3])$i#end", "123"),
        ] {
            assert_eq!(v(t).as_deref(), Ok(want), "{t}");
        }
        assert!(v("#if(true) x").is_err() && v("#set($x = )").is_err() && v("$input.path('nope')").is_err());
        assert!(v(&"#if(true)".repeat(5000)).is_err());
    }
}
