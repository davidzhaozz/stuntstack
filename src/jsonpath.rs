//! JSONPath, as API Gateway templates and Step Functions use it.
use serde_json::{Value, json};

#[derive(Debug, Clone)]
enum Step {
    Key(Vec<String>),
    Index(Vec<i64>),
    Slice(Option<i64>, Option<i64>),
    All,
    /// `..`: this value and everything inside it.
    Deep,
    Filter(Box<Test>),
}

#[derive(Debug, Clone)]
enum Test {
    And(Box<Test>, Box<Test>),
    Or(Box<Test>, Box<Test>),
    Not(Box<Test>),
    Is(Side, String, Side),
    Has(Side),
}

#[derive(Debug, Clone)]
enum Side {
    Path(Path, bool),
    Text(Value),
}

#[derive(Debug, Clone)]
pub struct Path(Vec<Step>);

struct Reader<'a> {
    text: &'a [char],
    at: usize,
}

impl Reader<'_> {
    fn peek(&self) -> Option<char> {
        self.text.get(self.at).copied()
    }
    fn eat(&mut self, s: &str) -> bool {
        let fits = s.chars().enumerate().all(|(i, c)| self.text.get(self.at + i) == Some(&c));
        if fits {
            self.at += s.chars().count();
        }
        fits
    }
    fn space(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.at += 1;
        }
    }
    fn quoted(&mut self) -> Option<String> {
        let q = self.peek().filter(|c| matches!(c, '\'' | '"'))?;
        self.at += 1;
        let mut s = String::new();
        loop {
            let c = self.peek()?;
            self.at += 1;
            match c {
                '\\' => { s.push(self.peek()?); self.at += 1 }
                c if c == q => return Some(s),
                c => s.push(c),
            }
        }
    }
    fn number(&mut self) -> Option<i64> {
        let from = self.at;
        if self.peek() == Some('-') { self.at += 1 }
        while self.peek().is_some_and(|c| c.is_ascii_digit()) { self.at += 1 }
        self.text[from..self.at].iter().collect::<String>().parse().ok()
    }

    fn steps(&mut self) -> Option<Vec<Step>> {
        let mut out = vec![];
        loop {
            if self.eat("..") {
                out.push(Step::Deep);
                if self.peek() == Some('[') { continue }
                out.push(self.name()?);
            } else if self.eat(".") {
                out.push(self.name()?);
            } else if self.eat("[") {
                self.space();
                let step = match self.peek()? {
                    '*' => { self.at += 1; Step::All }
                    '?' => {
                        self.at += 1;
                        self.space();
                        if !self.eat("(") { return None }
                        let t = self.or(0)?;
                        self.space();
                        if !self.eat(")") { return None }
                        Step::Filter(Box::new(t))
                    }
                    '\'' | '"' => {
                        let mut keys = vec![self.quoted()?];
                        loop {
                            self.space();
                            if !self.eat(",") { break }
                            self.space();
                            keys.push(self.quoted()?);
                        }
                        Step::Key(keys)
                    }
                    _ => {
                        let first = self.number();
                        self.space();
                        if self.eat(":") {
                            self.space();
                            Step::Slice(first, self.number())
                        } else {
                            let mut all = vec![first?];
                            while self.eat(",") {
                                self.space();
                                all.push(self.number()?);
                                self.space();
                            }
                            Step::Index(all)
                        }
                    }
                };
                self.space();
                if !self.eat("]") { return None }
                out.push(step);
            } else {
                return Some(out);
            }
        }
    }
    fn name(&mut self) -> Option<Step> {
        if self.eat("*") { return Some(Step::All) }
        let from = self.at;
        while self.peek().is_some_and(|c| c.is_alphanumeric() || "_-$@:".contains(c)) { self.at += 1 }
        (self.at > from).then(|| Step::Key(vec![self.text[from..self.at].iter().collect()]))
    }

    fn or(&mut self, deep: u8) -> Option<Test> {
        if deep > 20 { return None }
        let mut left = self.and(deep)?;
        loop {
            self.space();
            if !self.eat("||") { return Some(left) }
            left = Test::Or(Box::new(left), Box::new(self.and(deep)?));
        }
    }
    fn and(&mut self, deep: u8) -> Option<Test> {
        let mut left = self.one(deep)?;
        loop {
            self.space();
            if !self.eat("&&") { return Some(left) }
            left = Test::And(Box::new(left), Box::new(self.one(deep)?));
        }
    }
    fn one(&mut self, deep: u8) -> Option<Test> {
        self.space();
        if self.peek() == Some('!') && self.text.get(self.at + 1) != Some(&'=') {
            self.at += 1;
            return Some(Test::Not(Box::new(self.one(deep + 1).filter(|_| deep < 20)?)));
        }
        if self.eat("(") {
            let t = self.or(deep + 1)?;
            self.space();
            return self.eat(")").then_some(t);
        }
        let left = self.side()?;
        self.space();
        for op in ["==", "!=", "<=", ">=", "<", ">", "=~", "in "] {
            if self.eat(op) {
                self.space();
                return Some(Test::Is(left, op.trim().into(), self.side()?));
            }
        }
        Some(Test::Has(left))
    }
    fn side(&mut self) -> Option<Side> {
        match self.peek()? {
            c @ ('@' | '$') => { self.at += 1; Some(Side::Path(Path(self.steps()?), c == '$')) }
            '\'' | '"' => self.quoted().map(|s| Side::Text(json!(s))),
            '[' => {
                let from = self.at;
                while self.peek()? != ']' { self.at += 1 }
                self.at += 1;
                let text = self.text[from..self.at].iter().collect::<String>().replace('\'', "\"");
                serde_json::from_str(&text).ok().map(Side::Text)
            }
            '/' => {
                let from = self.at + 1;
                self.at += 1;
                while self.peek()? != '/' { self.at += 1 }
                self.at += 1;
                Some(Side::Text(json!(self.text[from..self.at - 1].iter().collect::<String>())))
            }
            _ => {
                let from = self.at;
                while self.peek().is_some_and(|c| c.is_alphanumeric() || "+-.".contains(c)) { self.at += 1 }
                serde_json::from_str(&self.text[from..self.at].iter().collect::<String>()).ok().map(Side::Text)
            }
        }
    }
}

impl Path {
    /// Reads a path that starts with `$`.
    pub fn parse(s: &str) -> Option<Path> {
        let text: Vec<char> = s.trim().chars().collect();
        let mut r = Reader { text: &text, at: 0 };
        if !r.eat("$") { return None }
        let steps = r.steps()?;
        (r.at == text.len()).then_some(Path(steps))
    }

    /// Whether it can only ever name one value.
    pub fn single(&self) -> bool {
        self.0.iter().all(|s| matches!(s, Step::Key(k) if k.len() == 1) || matches!(s, Step::Index(i) if i.len() == 1))
    }

    fn walk<'a>(&self, from: &'a Value, root: &'a Value) -> Vec<&'a Value> {
        let mut at = vec![from];
        for s in &self.0 {
            let mut next = vec![];
            for v in at {
                match s {
                    Step::Key(keys) => next.extend(keys.iter().filter_map(|k| v.as_object()?.get(k))),
                    Step::Index(all) => if let Some(a) = v.as_array() {
                        next.extend(all.iter().filter_map(|i| a.get(usize::try_from(if *i < 0 { a.len() as i64 + i } else { *i }).ok()?)));
                    },
                    Step::Slice(a, b) => if let Some(x) = v.as_array() {
                        let n = x.len() as i64;
                        let fit = |i: i64| (if i < 0 { n + i } else { i }).clamp(0, n) as usize;
                        let (a, b) = (fit(a.unwrap_or(0)), fit(b.unwrap_or(n)));
                        if a < b { next.extend(&x[a..b]) }
                    },
                    Step::All => match v {
                        Value::Array(a) => next.extend(a),
                        Value::Object(o) => next.extend(o.values()),
                        _ => {}
                    },
                    Step::Deep => deep(v, &mut next),
                    Step::Filter(t) => match v {
                        Value::Array(a) => next.extend(a.iter().filter(|x| holds(t, x, root))),
                        Value::Object(_) if holds(t, v, root) => next.push(v),
                        _ => {}
                    },
                }
            }
            at = next;
        }
        at
    }

    /// The value it names: one value, or a list when it can match many. `None` when a single value is missing.
    pub fn get(&self, v: &Value) -> Option<Value> {
        let found = self.walk(v, v);
        if self.single() { found.first().map(|v| (*v).clone()) } else { Some(Value::Array(found.into_iter().cloned().collect())) }
    }

    /// Puts a value where a simple path points, making objects on the way.
    pub fn set(&self, into: &mut Value, value: Value) -> Result<(), String> {
        let mut at = into;
        for s in &self.0 {
            match s {
                Step::Key(k) if k.len() == 1 => {
                    if at.is_null() { *at = json!({}) }
                    at = at.as_object_mut().ok_or("the path leads through something that is not an object")?.entry(k[0].clone()).or_insert(Value::Null);
                }
                Step::Index(i) if i.len() == 1 && i[0] >= 0 => at = at.get_mut(i[0] as usize).ok_or("the path names a list entry that does not exist")?,
                _ => return Err("the path has to name one place".into()),
            }
        }
        *at = value;
        Ok(())
    }
}

fn deep<'a>(v: &'a Value, out: &mut Vec<&'a Value>) {
    out.push(v);
    match v {
        Value::Array(a) => a.iter().for_each(|x| deep(x, out)),
        Value::Object(o) => o.values().for_each(|x| deep(x, out)),
        _ => {}
    }
}

fn holds(t: &Test, v: &Value, root: &Value) -> bool {
    let side = |s: &Side| match s {
        Side::Text(v) => Some(v.clone()),
        Side::Path(p, from_root) => p.walk(if *from_root { root } else { v }, root).first().map(|v| (*v).clone()),
    };
    match t {
        Test::And(a, b) => holds(a, v, root) && holds(b, v, root),
        Test::Or(a, b) => holds(a, v, root) || holds(b, v, root),
        Test::Not(a) => !holds(a, v, root),
        Test::Has(s) => side(s).is_some(),
        Test::Is(a, op, b) => {
            let (Some(a), Some(b)) = (side(a), side(b)) else { return op == "!=" };
            let same = a == b || a.as_f64().zip(b.as_f64()).is_some_and(|(a, b)| a == b);
            let order = a.as_f64().zip(b.as_f64()).and_then(|(a, b)| a.partial_cmp(&b)).or_else(|| Some(a.as_str()?.cmp(b.as_str()?)));
            match op.as_str() {
                "==" => same,
                "!=" => !same,
                "in" => b.as_array().is_some_and(|b| b.contains(&a)),
                "=~" => a.as_str().zip(b.as_str()).is_some_and(|(a, b)| regex_lite::Regex::new(b).is_ok_and(|r| r.is_match(a))),
                "<" => order.is_some_and(|o| o.is_lt()),
                ">" => order.is_some_and(|o| o.is_gt()),
                "<=" => order.is_some_and(|o| o.is_le()),
                _ => order.is_some_and(|o| o.is_ge()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths() {
        let v = json!({"a": {"b c": [1, 2, 3]}, "books": [{"n": "x", "p": 5, "t": ["q"]}, {"n": "y", "p": 15}], "z-1": null});
        for (p, want) in [
            ("$", v.clone()), ("$.a['b c'][1]", json!(2)), ("$.a['b c'][-1]", json!(3)), ("$.a['b c'][0:2]", json!([1, 2])), ("$.books[*].n", json!(["x", "y"])), ("$..n", json!(["x", "y"])),
            ("$.books[?(@.p > 10)].n", json!(["y"])), ("$.books[?(@.p < 10 && @.n == 'x')].p", json!([5])), ("$.books[?(@.t)].n", json!(["x"])), ("$.books[0,1].p", json!([5, 15])), ("$.z-1", json!(null)), ("$.none[*]", json!([])),
        ] {
            assert_eq!(Path::parse(p).unwrap().get(&v), Some(want), "{p}");
        }
        assert_eq!(Path::parse("$.none").unwrap().get(&v), None);
        assert!(["", "a", "$.", "$[", "$.a b", "$['a'"].iter().all(|p| Path::parse(p).is_none()));
        let mut t = json!({"x": 1});
        Path::parse("$.y.z").unwrap().set(&mut t, json!(2)).unwrap();
        assert_eq!(t, json!({"x": 1, "y": {"z": 2}}));
    }
}
