//! The DynamoDB expression language: conditions, updates and projections.
use super::value::{Item, Num, clean, compare, invalid, number, parts, size};
use crate::error::Result;
use serde_json::{Map, Value, json};
use std::{cell::RefCell, cmp::Ordering, collections::HashSet, sync::LazyLock};

static RESERVED: LazyLock<HashSet<&str>> = LazyLock::new(|| include_str!("reserved.txt").split_whitespace().collect());

#[derive(Clone, Debug, PartialEq)]
pub enum Part {
    Name(String),
    Index(usize),
}
pub type Path = Vec<Part>;

#[derive(Debug)]
pub enum Operand {
    Path(Path),
    Value(Value),
    Size(Path),
}

#[derive(Debug)]
pub enum Cond {
    And(Box<Cond>, Box<Cond>),
    Or(Box<Cond>, Box<Cond>),
    Not(Box<Cond>),
    Compare(&'static str, Operand, Operand),
    Between(Operand, Operand, Operand),
    In(Operand, Vec<Operand>),
    Exists(Path, bool),
    Type(Path, Value),
    BeginsWith(Operand, Operand),
    Contains(Operand, Operand),
}

#[derive(Debug)]
enum Set {
    Plain(Operand),
    IfNotExists(Path, Box<Set>),
    Append(Box<Set>, Box<Set>),
    Math(Box<Set>, bool, Box<Set>),
}

#[derive(Debug, Default)]
pub struct Update {
    set: Vec<(Path, Set)>,
    remove: Vec<Path>,
    add: Vec<(Path, Value)>,
    delete: Vec<(Path, Value)>,
}

/// The names and values a request supplies for its expressions.
pub struct Names {
    names: Item,
    values: Map<String, Value>,
    used: RefCell<HashSet<String>>,
    any: RefCell<bool>,
}

impl Names {
    pub fn of(input: &Value) -> Result<Names> {
        let values = input["ExpressionAttributeValues"].as_object().cloned().unwrap_or_default();
        let values = values.iter().map(|(k, v)| {
            clean(v, 0).map(|v| (k.clone(), v)).map_err(|e| invalid(format!("ExpressionAttributeValues contains invalid value: {} for key {k}", e.message)))
        }).collect::<Result<_>>()?;
        Ok(Names { names: input["ExpressionAttributeNames"].as_object().cloned().unwrap_or_default(), values, used: RefCell::default(), any: RefCell::new(false) })
    }

    /// Refuses names and values that no expression used, as DynamoDB does.
    pub fn all_used(&self) -> Result<()> {
        for (what, keys) in [("Names", self.names.keys().collect::<Vec<_>>()), ("Values", self.values.keys().collect())] {
            if !keys.is_empty() && !*self.any.borrow() {
                return Err(invalid(format!("ExpressionAttribute{what} can only be specified when using expressions")));
            }
            let left: Vec<_> = keys.into_iter().filter(|k| !self.used.borrow().contains(*k)).map(String::as_str).collect();
            if !left.is_empty() {
                return Err(invalid(format!("Value provided in ExpressionAttribute{what} unused in expressions: keys: {{{}}}", left.join(", "))));
            }
        }
        Ok(())
    }

    fn parser<'a>(&'a self, kind: &'static str, text: &str) -> Result<Parser<'a>> {
        *self.any.borrow_mut() = true;
        if text.is_empty() {
            return Err(invalid(format!("Invalid {kind}: The expression can not be empty;")));
        }
        if text.len() > 4096 {
            return Err(invalid(format!("Invalid {kind}: Expression size has exceeded the maximum allowed size;")));
        }
        Ok(Parser { tokens: tokens(kind, text)?, at: 0, depth: 0, kind, names: self })
    }

    pub fn condition(&self, kind: &'static str, input: &Value) -> Result<Option<Cond>> {
        let Some(text) = input[kind].as_str() else { return Ok(None) };
        let mut p = self.parser(kind, text)?;
        let c = p.or()?;
        p.end()?;
        Ok(Some(c))
    }

    pub fn projection(&self, input: &Value) -> Result<Option<Vec<Path>>> {
        if let Some(list) = input["AttributesToGet"].as_array() {
            return Ok(Some(list.iter().filter_map(|n| Some(vec![Part::Name(n.as_str()?.into())])).collect()));
        }
        let Some(text) = input["ProjectionExpression"].as_str() else { return Ok(None) };
        let mut p = self.parser("ProjectionExpression", text)?;
        let mut all = vec![p.path()?];
        while p.take(",") {
            all.push(p.path()?);
        }
        p.end()?;
        no_overlap("ProjectionExpression", &all)?;
        Ok(Some(all))
    }

    pub fn update(&self, input: &Value) -> Result<Option<Update>> {
        let Some(text) = input["UpdateExpression"].as_str() else { return Ok(None) };
        let mut p = self.parser("UpdateExpression", text)?;
        let (mut u, mut seen) = (Update::default(), HashSet::new());
        while p.at < p.tokens.len() {
            let word = p.tokens[p.at].to_uppercase();
            if !matches!(word.as_str(), "SET" | "REMOVE" | "ADD" | "DELETE") {
                return Err(p.syntax());
            }
            if !seen.insert(word.clone()) {
                return Err(invalid(format!("Invalid UpdateExpression: The \"{word}\" section can only be used once in an update expression;")));
            }
            p.at += 1;
            loop {
                let path = p.path()?;
                match word.as_str() {
                    "SET" => {
                        p.expect("=")?;
                        u.set.push((path, p.set_value()?));
                    }
                    "REMOVE" => u.remove.push(path),
                    _ => {
                        let v = p.value()?;
                        let kind = parts(&v).0;
                        let ok = matches!(kind, "SS" | "NS" | "BS") || (word == "ADD" && kind == "N");
                        if !ok {
                            return Err(invalid(format!("Invalid UpdateExpression: Incorrect operand type for operator or function; operator: {word}, operand type: {}", long_name(kind))));
                        }
                        if word == "ADD" { u.add.push((path, v)); } else { u.delete.push((path, v)); }
                    }
                }
                if !p.take(",") {
                    break;
                }
            }
        }
        no_overlap("UpdateExpression", &u.paths().cloned().collect::<Vec<_>>())?;
        Ok(Some(u))
    }
}

fn long_name(kind: &str) -> &str {
    match kind {
        "S" => "STRING", "N" => "NUMBER", "B" => "BINARY", "M" => "MAP", "L" => "LIST", "BOOL" => "BOOLEAN", "NULL" => "NULL", k => k,
    }
}

fn show(p: &Path) -> String {
    let parts: Vec<_> = p.iter().map(|p| match p { Part::Name(n) => n.clone(), Part::Index(i) => format!("[{i}]") }).collect();
    format!("[{}]", parts.join(", "))
}

fn no_overlap(kind: &str, all: &[Path]) -> Result<()> {
    for (i, a) in all.iter().enumerate() {
        for b in &all[i + 1..] {
            let n = a.len().min(b.len());
            if a[..n] == b[..n] {
                return Err(invalid(format!("Invalid {kind}: Two document paths overlap with each other; must remove or rewrite one of these paths; path one: {}, path two: {}", show(a), show(b))));
            }
        }
    }
    Ok(())
}

fn tokens(kind: &str, text: &str) -> Result<Vec<String>> {
    let c: Vec<char> = text.chars().collect();
    let (mut out, mut i) = (vec![], 0);
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    while i < c.len() {
        let start = i;
        i += 1;
        match c[start] {
            w if w.is_whitespace() => continue,
            w if word(w) || w == '#' || w == ':' => {
                while i < c.len() && word(c[i]) {
                    i += 1;
                }
            }
            '<' | '>' if i < c.len() && (c[i] == '=' || (c[start] == '<' && c[i] == '>')) => i += 1,
            '<' | '>' | '=' | '(' | ')' | '[' | ']' | ',' | '.' | '+' | '-' => {}
            bad => {
                let near: String = c[start.saturating_sub(5)..(start + 6).min(c.len())].iter().collect();
                return Err(invalid(format!("Invalid {kind}: Syntax error; token: \"{bad}\", near: \"{near}\"")));
            }
        }
        out.push(c[start..i].iter().collect());
    }
    Ok(out)
}

struct Parser<'a> {
    tokens: Vec<String>,
    at: usize,
    depth: usize,
    kind: &'static str,
    names: &'a Names,
}

impl Parser<'_> {
    fn peek(&self) -> &str {
        self.tokens.get(self.at).map_or("", String::as_str)
    }
    fn syntax(&self) -> crate::error::AwsError {
        let near = self.tokens[self.at.saturating_sub(1)..(self.at + 2).min(self.tokens.len())].join(" ");
        let token = if self.at < self.tokens.len() { self.peek() } else { "<EOF>" };
        invalid(format!("Invalid {}: Syntax error; token: \"{token}\", near: \"{near}\"", self.kind))
    }
    fn end(&self) -> Result<()> {
        if self.at == self.tokens.len() { Ok(()) } else { Err(self.syntax()) }
    }
    fn take(&mut self, t: &str) -> bool {
        let yes = self.peek().eq_ignore_ascii_case(t) && !t.is_empty();
        self.at += yes as usize;
        yes
    }
    fn expect(&mut self, t: &str) -> Result<()> {
        if self.take(t) { Ok(()) } else { Err(self.syntax()) }
    }
    fn deeper(&mut self) -> Result<()> {
        self.depth += 1;
        if self.depth > 100 { Err(invalid(format!("Invalid {}: The expression is nested too deeply;", self.kind))) } else { Ok(()) }
    }

    fn name(&mut self) -> Result<String> {
        let t = self.peek().to_string();
        let first = t.chars().next().unwrap_or(' ');
        if first == '#' {
            self.at += 1;
            self.names.used.borrow_mut().insert(t.clone());
            return self.names.names.get(&t).and_then(Value::as_str).map(String::from)
                .ok_or_else(|| invalid(format!("Invalid {}: An expression attribute name used in the document path is not defined; attribute name: {t}", self.kind)));
        }
        if !(first.is_ascii_alphabetic() || first == '_') {
            return Err(self.syntax());
        }
        if RESERVED.contains(t.to_uppercase().as_str()) {
            return Err(invalid(format!("Invalid {}: Attribute name is a reserved keyword; reserved keyword: {t}", self.kind)));
        }
        self.at += 1;
        Ok(t)
    }

    fn path(&mut self) -> Result<Path> {
        let mut p = vec![Part::Name(self.name()?)];
        loop {
            if self.take(".") {
                p.push(Part::Name(self.name()?));
            } else if self.take("[") {
                p.push(Part::Index(self.peek().parse().map_err(|_| self.syntax())?));
                self.at += 1;
                self.expect("]")?;
            } else {
                return Ok(p);
            }
        }
    }

    fn value(&mut self) -> Result<Value> {
        let t = self.peek().to_string();
        if !t.starts_with(':') {
            return Err(self.syntax());
        }
        self.at += 1;
        self.names.used.borrow_mut().insert(t.clone());
        self.names.values.get(&t).cloned()
            .ok_or_else(|| invalid(format!("Invalid {}: An expression attribute value used in expression is not defined; attribute value: {t}", self.kind)))
    }

    fn is_call(&self) -> bool {
        self.tokens.get(self.at + 1).is_some_and(|t| t == "(")
    }

    fn operand(&mut self) -> Result<Operand> {
        if self.peek().starts_with(':') {
            return Ok(Operand::Value(self.value()?));
        }
        if self.is_call() {
            if self.peek() != "size" {
                return Err(self.unknown_function());
            }
            self.at += 2;
            let p = self.path()?;
            self.expect(")")?;
            return Ok(Operand::Size(p));
        }
        Ok(Operand::Path(self.path()?))
    }

    fn unknown_function(&self) -> crate::error::AwsError {
        invalid(format!("Invalid {}: Invalid function name; function: {}", self.kind, self.peek()))
    }

    fn or(&mut self) -> Result<Cond> {
        self.deeper()?;
        let mut a = self.and()?;
        while self.take("OR") {
            a = Cond::Or(Box::new(a), Box::new(self.and()?));
        }
        self.depth -= 1;
        Ok(a)
    }
    fn and(&mut self) -> Result<Cond> {
        let mut a = self.not()?;
        while self.take("AND") {
            a = Cond::And(Box::new(a), Box::new(self.not()?));
        }
        Ok(a)
    }
    fn not(&mut self) -> Result<Cond> {
        if self.take("NOT") {
            self.deeper()?;
            let c = Cond::Not(Box::new(self.not()?));
            self.depth -= 1;
            return Ok(c);
        }
        if self.take("(") {
            let c = self.or()?;
            self.expect(")")?;
            return Ok(c);
        }
        self.test()
    }

    fn test(&mut self) -> Result<Cond> {
        if self.is_call() && self.peek() != "size" {
            let name = self.peek().to_string();
            if !matches!(name.as_str(), "attribute_exists" | "attribute_not_exists" | "attribute_type" | "begins_with" | "contains") {
                return Err(self.unknown_function());
            }
            self.at += 2;
            let c = match name.as_str() {
                "attribute_exists" => Cond::Exists(self.path()?, true),
                "attribute_not_exists" => Cond::Exists(self.path()?, false),
                "attribute_type" => {
                    let p = self.path()?;
                    self.expect(",")?;
                    Cond::Type(p, self.value()?)
                }
                _ => {
                    let a = self.operand()?;
                    self.expect(",")?;
                    let b = self.operand()?;
                    if name == "contains" { Cond::Contains(a, b) } else { Cond::BeginsWith(a, b) }
                }
            };
            self.expect(")")?;
            return Ok(c);
        }
        let a = self.operand()?;
        for op in ["=", "<>", "<=", ">=", "<", ">"] {
            if self.take(op) {
                return Ok(Cond::Compare(op, a, self.operand()?));
            }
        }
        if self.take("BETWEEN") {
            let low = self.operand()?;
            self.expect("AND")?;
            let high = self.operand()?;
            if let (Operand::Value(l), Operand::Value(h)) = (&low, &high) && compare(l, h) == Some(Ordering::Greater) {
                return Err(invalid(format!("Invalid {}: The BETWEEN operator requires upper bound to be greater than or equal to lower bound; lower bound operand: AttributeValue: {l}, upper bound operand: AttributeValue: {h}", self.kind)));
            }
            return Ok(Cond::Between(a, low, high));
        }
        if self.take("IN") {
            self.expect("(")?;
            let mut all = vec![self.operand()?];
            while self.take(",") {
                all.push(self.operand()?);
            }
            self.expect(")")?;
            return Ok(Cond::In(a, all));
        }
        Err(self.syntax())
    }

    fn set_value(&mut self) -> Result<Set> {
        let a = self.set_operand()?;
        for (sign, minus) in [("+", false), ("-", true)] {
            if self.take(sign) {
                return Ok(Set::Math(Box::new(a), minus, Box::new(self.set_operand()?)));
            }
        }
        Ok(a)
    }
    fn set_operand(&mut self) -> Result<Set> {
        if !self.is_call() {
            return Ok(Set::Plain(self.operand()?));
        }
        let name = self.peek().to_string();
        if !matches!(name.as_str(), "if_not_exists" | "list_append") {
            return Err(self.unknown_function());
        }
        self.deeper()?;
        self.at += 2;
        let s = if name == "if_not_exists" {
            let p = self.path()?;
            self.expect(",")?;
            Set::IfNotExists(p, Box::new(self.set_operand()?))
        } else {
            let a = self.set_operand()?;
            self.expect(",")?;
            Set::Append(Box::new(a), Box::new(self.set_operand()?))
        };
        self.expect(")")?;
        self.depth -= 1;
        Ok(s)
    }
}

pub fn get<'a>(item: &'a Item, path: &Path) -> Option<&'a Value> {
    let Part::Name(first) = &path[0] else { return None };
    let mut at = item.get(first)?;
    for p in &path[1..] {
        at = match p {
            Part::Name(n) => at["M"].get(n)?,
            Part::Index(i) => at["L"].get(i)?,
        };
    }
    Some(at)
}

fn resolve(o: &Operand, item: &Item) -> Option<Value> {
    match o {
        Operand::Value(v) => Some(v.clone()),
        Operand::Path(p) => get(item, p).cloned(),
        Operand::Size(p) => {
            let v = get(item, p)?;
            let (kind, x) = parts(v);
            let n = match kind {
                "S" => x.as_str()?.chars().count(),
                "B" => size(v),
                "SS" | "NS" | "BS" | "L" => x.as_array()?.len(),
                "M" => x.as_object()?.len(),
                _ => return None,
            };
            Some(json!({"N": n.to_string()}))
        }
    }
}

impl Cond {
    pub fn holds(&self, item: &Item) -> bool {
        let r = |o| resolve(o, item);
        match self {
            Cond::And(a, b) => a.holds(item) && b.holds(item),
            Cond::Or(a, b) => a.holds(item) || b.holds(item),
            Cond::Not(a) => !a.holds(item),
            Cond::Exists(p, want) => get(item, p).is_some() == *want,
            Cond::Type(p, kind) => get(item, p).is_some_and(|v| parts(v).0 == kind["S"].as_str().unwrap_or("")),
            Cond::Compare("=", a, b) => r(a).zip(r(b)).is_some_and(|(a, b)| a == b),
            Cond::Compare("<>", a, b) => r(a) != r(b),
            Cond::Compare(op, a, b) => r(a).zip(r(b)).and_then(|(a, b)| compare(&a, &b)).is_some_and(|o| match *op {
                "<" => o.is_lt(),
                "<=" => o.is_le(),
                ">" => o.is_gt(),
                _ => o.is_ge(),
            }),
            Cond::Between(v, low, high) => r(v).is_some_and(|v| {
                r(low).and_then(|l| compare(&v, &l)).is_some_and(Ordering::is_ge) && r(high).and_then(|h| compare(&v, &h)).is_some_and(Ordering::is_le)
            }),
            Cond::In(v, all) => r(v).is_some_and(|v| all.iter().any(|a| r(a).as_ref() == Some(&v))),
            Cond::BeginsWith(a, b) => r(a).zip(r(b)).is_some_and(|(a, b)| match (parts(&a), parts(&b)) {
                (("S", a), ("S", b)) => a.as_str().unwrap_or("").starts_with(b.as_str().unwrap_or("")),
                (("B", _), ("B", _)) => super::value::key_bytes(&a).unwrap_or_default().starts_with(&super::value::key_bytes(&b).unwrap_or_default()),
                _ => false,
            }),
            Cond::Contains(a, b) => r(a).zip(r(b)).is_some_and(|(a, b)| {
                let ((kind, x), (want, y)) = (parts(&a), parts(&b));
                match kind {
                    "S" => want == "S" && x.as_str().unwrap_or("").contains(y.as_str().unwrap_or("")),
                    "L" => x.as_array().is_some_and(|l| l.contains(&b)),
                    "SS" | "NS" | "BS" => kind.starts_with(want) && want.len() == 1 && x.as_array().is_some_and(|l| l.contains(y)),
                    "B" => want == "B" && {
                        let (h, n) = (super::value::key_bytes(&a).unwrap_or_default(), super::value::key_bytes(&b).unwrap_or_default());
                        n.is_empty() || h.windows(n.len()).any(|w| w == n)
                    },
                    _ => false,
                }
            }),
        }
    }
}

fn no_attribute() -> crate::error::AwsError {
    invalid("The provided expression refers to an attribute that does not exist in the item")
}
fn wrong_type() -> crate::error::AwsError {
    invalid("An operand in the update expression has an incorrect data type")
}

fn evaluate(s: &Set, item: &Item) -> Result<Value> {
    match s {
        Set::Plain(o) => resolve(o, item).ok_or_else(no_attribute),
        Set::IfNotExists(p, other) => get(item, p).cloned().map_or_else(|| evaluate(other, item), Ok),
        Set::Append(a, b) => {
            let (a, b) = (evaluate(a, item)?, evaluate(b, item)?);
            let (Some(x), Some(y)) = (a["L"].as_array(), b["L"].as_array()) else { return Err(wrong_type()) };
            let joined = [&x[..], &y[..]].concat();
            Ok(json!({"L": joined}))
        }
        Set::Math(a, minus, b) => {
            let (a, b) = (evaluate(a, item)?, evaluate(b, item)?);
            let (Some(x), Some(y)) = (number(&a), number(&b)) else { return Err(wrong_type()) };
            Ok(number_value(x.add(&if *minus { y.negate() } else { y })?))
        }
    }
}
fn number_value(n: Num) -> Value {
    json!({"N": n.to_string()})
}

/// The place that holds the last part of a path.
enum Spot<'a> {
    Map(&'a mut Item, &'a str),
    List(&'a mut Vec<Value>, usize),
}

fn spot<'a>(item: &'a mut Item, path: &'a Path) -> Option<Spot<'a>> {
    let Part::Name(first) = &path[0] else { return None };
    if path.len() == 1 {
        return Some(Spot::Map(item, first));
    }
    let mut at = item.get_mut(first)?;
    for p in &path[1..path.len() - 1] {
        at = match p {
            Part::Name(n) => at.get_mut("M")?.get_mut(n)?,
            Part::Index(i) => at.get_mut("L")?.get_mut(i)?,
        };
    }
    match path.last()? {
        Part::Name(n) => Some(Spot::Map(at.get_mut("M")?.as_object_mut()?, n)),
        Part::Index(i) => Some(Spot::List(at.get_mut("L")?.as_array_mut()?, *i)),
    }
}

fn place(item: &mut Item, path: &Path, v: Value) -> Result<()> {
    match spot(item, path) {
        Some(Spot::Map(m, n)) => {
            m.insert(n.into(), v);
        }
        // Past the end means "add to the end".
        Some(Spot::List(l, i)) => if i < l.len() { l[i] = v } else { l.push(v) },
        None => return Err(invalid("The document path provided in the update expression is invalid for update")),
    }
    Ok(())
}

fn take_out(item: &mut Item, path: &Path) -> Result<()> {
    match spot(item, path) {
        Some(Spot::Map(m, n)) => {
            m.shift_remove(n);
        }
        Some(Spot::List(l, i)) => if i < l.len() { l.remove(i); },
        None => return Err(invalid("The document path provided in the update expression is invalid for update")),
    }
    Ok(())
}

impl Update {
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.set.iter().map(|s| &s.0).chain(&self.remove).chain(self.add.iter().map(|a| &a.0)).chain(self.delete.iter().map(|d| &d.0))
    }

    pub fn apply(&self, old: &Item) -> Result<Item> {
        let mut new = old.clone();
        // Every value is worked out from the item as it was before the update.
        let set = self.set.iter().map(|(p, s)| Ok((p, evaluate(s, old)?))).collect::<Result<Vec<_>>>()?;
        for (p, v) in set {
            place(&mut new, p, v)?;
        }
        for (p, v) in &self.add {
            let sum = match get(old, p) {
                None => v.clone(),
                Some(was) => {
                    let ((kind, a), (add, b)) = (parts(was), parts(v));
                    if kind != add {
                        return Err(wrong_type());
                    }
                    if kind == "N" { number_value(number(was).unwrap().add(&number(v).unwrap())?) } else {
                        let mut all = a.as_array().unwrap().clone();
                        all.extend(b.as_array().unwrap().iter().filter(|x| !a.as_array().unwrap().contains(x)).cloned());
                        clean(&json!({kind: all}), 0)?
                    }
                }
            };
            place(&mut new, p, sum)?;
        }
        for (p, v) in &self.delete {
            let Some(was) = get(old, p) else { continue };
            let ((kind, a), (gone, b)) = (parts(was), parts(v));
            if kind != gone {
                return Err(wrong_type());
            }
            let left: Vec<_> = a.as_array().unwrap().iter().filter(|x| !b.as_array().unwrap().contains(x)).collect();
            // A set cannot be empty, so removing the last member removes the attribute.
            if left.is_empty() { take_out(&mut new, p)?; } else { place(&mut new, p, json!({kind: left}))?; }
        }
        // From the highest list position down, so earlier removals do not shift later ones.
        let mut remove: Vec<_> = self.remove.iter().collect();
        remove.sort_by_key(|p| match p.last() { Some(Part::Index(i)) => std::cmp::Reverse(*i), _ => std::cmp::Reverse(0) });
        for p in remove {
            take_out(&mut new, p)?;
        }
        Ok(new)
    }
}

/// Keeps only the chosen paths, with the maps and lists around them.
pub fn project(item: &Item, paths: &[Path]) -> Item {
    let refs: Vec<&[Part]> = paths.iter().map(Vec::as_slice).collect();
    pick_map(item, &refs)
}

fn pick_map(m: &Item, paths: &[&[Part]]) -> Item {
    m.iter().filter_map(|(k, v)| {
        let below: Vec<&[Part]> = paths.iter().filter(|p| matches!(&p[0], Part::Name(n) if n == k)).map(|p| &p[1..]).collect();
        Some((k.clone(), pick(v, &below)?))
    }).collect()
}

fn pick(v: &Value, paths: &[&[Part]]) -> Option<Value> {
    if paths.is_empty() {
        return None;
    }
    if paths.iter().any(|p| p.is_empty()) {
        return Some(v.clone());
    }
    match parts(v) {
        ("M", m) => Some(pick_map(m.as_object()?, paths)).filter(|m| !m.is_empty()).map(|m| json!({"M": m})),
        ("L", l) => {
            let found: Vec<_> = l.as_array()?.iter().enumerate().filter_map(|(i, v)| {
                let below: Vec<&[Part]> = paths.iter().filter(|p| p[0] == Part::Index(i)).map(|p| &p[1..]).collect();
                pick(v, &below)
            }).collect();
            (!found.is_empty()).then(|| json!({"L": found}))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item() -> Item {
        json!({"id": {"S": "a"}, "n": {"N": "5"}, "tags": {"SS": ["x", "y"]}, "lst": {"L": [{"N": "1"}, {"N": "2"}, {"N": "3"}]}, "m": {"M": {"deep": {"S": "deep"}, "k": {"N": "1"}}}}).as_object().unwrap().clone()
    }
    fn request(kind: &str, e: &str) -> Value {
        let mut v = json!({"ExpressionAttributeNames": {"#n": "n"}, "ExpressionAttributeValues": {":one": {"N": "1"}, ":five": {"N": "5.0"}, ":a": {"S": "a"}, ":d": {"S": "de"}, ":x": {"S": "x"}, ":s": {"SS": ["x", "z"]}, ":l": {"L": [{"N": "9"}]}, ":t": {"S": "N"}}});
        v[kind] = json!(e);
        v
    }
    fn holds(e: &str) -> Result<bool> {
        let r = request("ConditionExpression", e);
        Ok(Names::of(&r)?.condition("ConditionExpression", &r)?.unwrap().holds(&item()))
    }
    fn update(e: &str) -> Result<Value> {
        let r = request("UpdateExpression", e);
        Names::of(&r)?.update(&r)?.unwrap().apply(&item()).map(Value::Object)
    }

    #[test]
    fn conditions() {
        for yes in ["#n = :five", "id = :a AND #n > :one", "id = :x OR (#n BETWEEN :one AND :five)", "NOT id = :x", "attribute_exists(m.deep)", "attribute_not_exists(m.nope)", "begins_with(m.deep, :d)", "contains(tags, :x)", "contains(lst, :one)", "size(lst) > :one",
            "id IN (:x, :a)", "attribute_type(#n, :t)", "lst[0] = :one", "nope <> :a", "id<>:x and #n>=:five", "contains(m.deep, :d)", "NOT NOT id = :a"] {
            assert!(holds(yes).unwrap(), "{yes}");
        }
        for no in ["id = :x", "#n < :five", "id > :one", "nope = :a", "lst[9] = :one", "id = :x OR id = :d AND id = :a", "size(nope) > :one"] {
            assert!(!holds(no).unwrap(), "{no}");
        }
        for bad in ["", "id", "id = ", "id == :a", "name = :a", "id = :nope", "#nope = :a", "foo(id)", "id = :a id = :a", "(id = :a", "#n BETWEEN :five AND :one", &"(".repeat(3000)] {
            assert!(holds(bad).is_err(), "{bad}");
        }
    }
    #[test]
    fn updates() {
        assert_eq!(update("SET #n = #n + :one, m.fresh = :a, extra = if_not_exists(extra, :x) REMOVE m.k").unwrap(),
            json!({"id": {"S": "a"}, "n": {"N": "6"}, "tags": {"SS": ["x", "y"]}, "lst": {"L": [{"N": "1"}, {"N": "2"}, {"N": "3"}]}, "m": {"M": {"deep": {"S": "deep"}, "fresh": {"S": "a"}}}, "extra": {"S": "x"}}));
        assert_eq!(update("REMOVE lst[0], lst[2] SET lst[1] = :a").unwrap()["lst"], json!({"L": [{"S": "a"}]}));
        assert_eq!(update("SET lst = list_append(:l, lst)").unwrap()["lst"]["L"][0], json!({"N": "9"}));
        assert_eq!(update("SET lst[50] = :a").unwrap()["lst"]["L"][3], json!({"S": "a"}));
        assert_eq!(update("ADD tags :s, #n :one, fresh :one").unwrap()["tags"], json!({"SS": ["x", "y", "z"]}));
        assert_eq!(update("DELETE tags :s").unwrap()["tags"], json!({"SS": ["y"]}));
        // Values come from the item as it was, so this swaps them.
        let swapped = update("SET id = #n, #n = id").unwrap();
        assert_eq!((&swapped["id"], &swapped["n"]), (&json!({"N": "5"}), &json!({"S": "a"})));
        for bad in ["SET a = nope", "SET a.b.c = :a", "SET id = id + :one", "SET m = :a, m.k = :a", "ADD id :one", "ADD x :a", "SET a = :a SET b = :a", "PUT a = :a", "SET a :a"] {
            assert!(update(bad).is_err(), "{bad}");
        }
    }
    #[test]
    fn projections() {
        let r = json!({"ProjectionExpression": "id, m.k, lst[1], nope"});
        let paths = Names::of(&r).unwrap().projection(&r).unwrap().unwrap();
        assert_eq!(Value::Object(project(&item(), &paths)), json!({"id": {"S": "a"}, "lst": {"L": [{"N": "2"}]}, "m": {"M": {"k": {"N": "1"}}}}));
    }
}
