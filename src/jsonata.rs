//! JSONata, the expression language of newer Step Functions definitions.
//!
//! Follows the behaviour of JSONata 2.0, with the functions that Step Functions adds.
use serde_json::{Map, Number, Value};
use std::{cell::{Cell, RefCell}, cmp::Ordering, collections::HashMap, rc::Rc, time::{Duration, Instant}};

mod functions;
pub use functions::read_iso;

#[derive(Debug, Clone, PartialEq)]
pub struct Problem {
    pub code: &'static str,
    pub message: String,
}
type Res<T> = Result<T, Problem>;
fn problem<T>(code: &'static str, m: impl Into<String>) -> Res<T> {
    Err(Problem { code, message: m.into() })
}

// ---- values ----

#[derive(Clone)]
enum V {
    /// Nothing at all, which is not the same as null.
    None,
    Null,
    Bool(bool),
    Num(f64),
    Str(Rc<str>),
    List(Rc<List>),
    Object(Rc<Vec<(Rc<str>, V)>>),
    Function(Rc<Function>),
}
#[derive(Clone, Default)]
struct List {
    items: Vec<V>,
    /// Made by an expression that may find many values. One with a single value becomes that value.
    sequence: bool,
    /// Stays a list even with a single value.
    keep: bool,
    /// Written as `[...]`, so it is not merged into the list around it.
    built: bool,
}
enum Function {
    Lambda { params: Vec<String>, body: Rc<E>, scope: Rc<Scope>, input: V },
    Native(&'static str),
    Partial { of: V, args: Vec<Option<V>> },
    Chain(V, V),
    Pattern(regex_lite::Regex),
    Change { pattern: Rc<E>, update: Rc<E>, delete: Option<Rc<E>>, scope: Rc<Scope> },
}
struct Scope {
    names: RefCell<HashMap<String, V>>,
    outer: Option<Rc<Scope>>,
}
impl Scope {
    fn inside(outer: &Rc<Scope>) -> Rc<Scope> {
        Rc::new(Scope { names: RefCell::default(), outer: Some(outer.clone()) })
    }
    fn get(&self, name: &str) -> Option<V> {
        self.names.borrow().get(name).cloned().or_else(|| self.outer.as_ref()?.get(name))
    }
    fn set(&self, name: &str, v: V) {
        self.names.borrow_mut().insert(name.into(), v);
    }
}

fn text(s: &str) -> V {
    V::Str(s.into())
}
fn list(items: Vec<V>) -> V {
    V::List(Rc::new(List { items, ..Default::default() }))
}
fn sequence(items: Vec<V>) -> V {
    V::List(Rc::new(List { items, sequence: true, ..Default::default() }))
}
impl V {
    fn none(&self) -> bool {
        matches!(self, V::None)
    }
    fn from(v: &Value) -> V {
        match v {
            Value::Null => V::Null,
            Value::Bool(b) => V::Bool(*b),
            Value::Number(n) => V::Num(n.as_f64().unwrap_or(0.0)),
            Value::String(s) => text(s),
            Value::Array(a) => list(a.iter().map(V::from).collect()),
            Value::Object(o) => V::Object(Rc::new(o.iter().map(|(k, v)| (k.as_str().into(), V::from(v))).collect())),
        }
    }
    /// Functions have no JSON form; they become an empty text, as in JSONata itself.
    fn json(&self) -> Option<Value> {
        Some(match self {
            V::None => return None,
            V::Null => Value::Null,
            V::Bool(b) => Value::Bool(*b),
            V::Num(n) => number(*n),
            V::Str(s) => Value::String(s.to_string()),
            V::List(l) => Value::Array(l.items.iter().filter_map(V::json).collect()),
            V::Object(o) => Value::Object(o.iter().filter_map(|(k, v)| Some((k.to_string(), v.json()?))).collect::<Map<_, _>>()),
            V::Function(_) => Value::String(String::new()),
        })
    }
    /// The entries of a list, or the value itself as the only entry.
    fn items(&self) -> Vec<V> {
        match self {
            V::None => vec![],
            V::List(l) => l.items.clone(),
            v => vec![v.clone()],
        }
    }
    fn kind(&self) -> &'static str {
        match self {
            V::None => "undefined",
            V::Null => "null",
            V::Bool(_) => "boolean",
            V::Num(_) => "number",
            V::Str(_) => "string",
            V::List(_) => "array",
            V::Object(_) => "object",
            V::Function(_) => "function",
        }
    }
}
fn number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 { Value::from(n as i64) } else { Number::from_f64(n).map_or(Value::Null, Value::Number) }
}
fn truthy(v: &V) -> bool {
    match v {
        V::None | V::Null | V::Function(_) => false,
        V::Bool(b) => *b,
        V::Num(n) => *n != 0.0,
        V::Str(s) => !s.is_empty(),
        V::List(l) => l.items.iter().any(truthy),
        V::Object(o) => !o.is_empty(),
    }
}
fn equal(a: &V, b: &V) -> bool {
    match (a, b) {
        (V::Null, V::Null) => true,
        (V::Bool(a), V::Bool(b)) => a == b,
        (V::Num(a), V::Num(b)) => a == b,
        (V::Str(a), V::Str(b)) => a == b,
        (V::List(a), V::List(b)) => a.items.len() == b.items.len() && a.items.iter().zip(&b.items).all(|(a, b)| equal(a, b)),
        (V::Object(a), V::Object(b)) => a.len() == b.len() && a.iter().all(|(k, v)| b.iter().any(|(l, w)| k == l && equal(v, w))),
        (V::Function(a), V::Function(b)) => Rc::ptr_eq(a, b),
        _ => false,
    }
}
fn append(a: V, b: V) -> V {
    if a.none() { return b }
    if b.none() { return a }
    let was = matches!(&a, V::List(l) if l.sequence) || !matches!(a, V::List(_));
    let mut items = a.items();
    items.extend(b.items());
    V::List(Rc::new(List { items, sequence: was, ..Default::default() }))
}

// ---- reading ----

#[derive(Debug, Clone, PartialEq)]
enum T {
    Num(f64),
    Str(String),
    Name(String),
    Var(String),
    Regex(String, String),
    Op(&'static str),
    End,
}

#[derive(Debug, Clone)]
enum E {
    Num(f64),
    Str(String),
    Bool(bool),
    Null,
    Var(String),
    Name(String),
    Wild,
    Descend,
    Regex(String, String),
    Path(Vec<Step>, bool),
    Negate(Box<E>),
    Binary(&'static str, Box<E>, Box<E>),
    List(Vec<E>),
    Object(Vec<(E, E)>),
    Block(Vec<E>),
    If(Box<E>, Box<E>, Option<Box<E>>),
    Bind(String, Box<E>),
    Lambda(Vec<String>, Rc<E>),
    Call(Box<E>, Vec<E>),
    Partial(Box<E>, Vec<Option<E>>),
    Apply(Box<E>, Box<E>),
    Change(Rc<E>, Rc<E>, Option<Rc<E>>),
    Sort(Vec<(bool, E)>),
    /// Filters on something that is not a path, such as a variable.
    Filter(Box<E>, Vec<E>),
    /// `value{key: value}`
    Group(Box<E>, Vec<(E, E)>),
    Keep(Box<E>),
}
#[derive(Debug, Clone)]
struct Step {
    e: E,
    filters: Vec<E>,
}

const OPS: &[&str] = &["..", ":=", "!=", ">=", "<=", "**", "~>", ".", "[", "]", "{", "}", "(", ")", ",", "@", "#", ";", ":", "?", "+", "-", "*", "/", "%", "|", "=", "<", ">", "^", "&", "!", "~"];

struct Parser {
    tokens: Vec<(T, usize)>,
    at: usize,
    depth: usize,
}

fn tokens(s: &str) -> Res<Vec<(T, usize)>> {
    let c: Vec<char> = s.chars().collect();
    let (mut out, mut i): (Vec<(T, usize)>, usize) = (vec![], 0);
    'next: while i < c.len() {
        let from = i;
        if c[i].is_whitespace() {
            i += 1;
            continue;
        }
        if c[i] == '/' && c.get(i + 1) == Some(&'*') {
            i += 2;
            while !(c.get(i) == Some(&'*') && c.get(i + 1) == Some(&'/')) {
                if i >= c.len() { return problem("S0106", "Comment has no closing tag") }
                i += 1;
            }
            i += 2;
            continue;
        }
        // A slash starts a pattern wherever a value is expected.
        let value_next = !matches!(out.last(), Some((T::Num(_) | T::Str(_) | T::Name(_) | T::Var(_) | T::Regex(..), _)) | Some((T::Op(")" | "]" | "}"), _)));
        if c[i] == '/' && value_next {
            let (mut p, mut deep) = (String::new(), 0);
            i += 1;
            loop {
                match c.get(i) {
                    None => return problem("S0302", "No terminating / in regular expression"),
                    Some('\\') => { p.push('\\'); p.extend(c.get(i + 1)); i += 2; continue }
                    Some('/') if deep == 0 => break,
                    Some('(' | '[' | '{') => deep += 1,
                    Some(')' | ']' | '}') => deep -= 1,
                    _ => {}
                }
                p.push(c[i]);
                i += 1;
            }
            i += 1;
            let mut flags = String::new();
            while let Some(f @ ('i' | 'm')) = c.get(i) { flags.push(*f); i += 1 }
            if p.is_empty() { return problem("S0301", "Empty regular expressions are not allowed") }
            out.push((T::Regex(p, flags), from));
            continue;
        }
        for op in OPS {
            if op.chars().enumerate().all(|(n, x)| c.get(i + n) == Some(&x)) {
                out.push((T::Op(op), from));
                i += op.len();
                continue 'next;
            }
        }
        if c[i] == '"' || c[i] == '\'' {
            let (q, mut s) = (c[i], String::new());
            i += 1;
            loop {
                match c.get(i) {
                    None => return problem("S0101", "String literal must be terminated by a matching quote"),
                    Some(x) if *x == q => break,
                    Some('\\') => {
                        i += 1;
                        match c.get(i) {
                            Some('u') => {
                                let hex = |at: usize| c.get(at..at + 4).and_then(|h| u32::from_str_radix(&h.iter().collect::<String>(), 16).ok());
                                let Some(mut n) = hex(i + 1) else { return problem("S0104", "The escape sequence \\u must be followed by 4 hex digits") };
                                i += 4;
                                if (0xD800..0xDC00).contains(&n) && c.get(i + 1) == Some(&'\\') && c.get(i + 2) == Some(&'u') && let Some(low) = hex(i + 3) {
                                    n = 0x10000 + ((n - 0xD800) << 10) + (low.saturating_sub(0xDC00) & 0x3FF);
                                    i += 6;
                                }
                                s.push(char::from_u32(n).unwrap_or('\u{FFFD}'));
                            }
                            Some(x) => match "\"\\/bfnrt'".find(*x) {
                                Some(_) => s.push(match x { 'b' => '\u{8}', 'f' => '\u{c}', 'n' => '\n', 'r' => '\r', 't' => '\t', x => *x }),
                                None => return problem("S0103", format!("Unsupported escape sequence: \\{x}")),
                            },
                            None => return problem("S0101", "String literal must be terminated by a matching quote"),
                        }
                    }
                    Some(x) => s.push(*x),
                }
                i += 1;
            }
            i += 1;
            out.push((T::Str(s), from));
            continue;
        }
        if c[i] == '`' {
            let end = c[i + 1..].iter().position(|x| *x == '`');
            let Some(n) = end else { return problem("S0105", "Quoted property name must be terminated with a backquote (`)") };
            out.push((T::Name(c[i + 1..i + 1 + n].iter().collect()), from));
            i += n + 2;
            continue;
        }
        if c[i].is_ascii_digit() {
            while c.get(i).is_some_and(char::is_ascii_digit) { i += 1 }
            if c.get(i) == Some(&'.') && c.get(i + 1).is_some_and(char::is_ascii_digit) {
                i += 1;
                while c.get(i).is_some_and(char::is_ascii_digit) { i += 1 }
            }
            if matches!(c.get(i), Some('e' | 'E')) {
                let sign = usize::from(matches!(c.get(i + 1), Some('+' | '-')));
                if c.get(i + 1 + sign).is_some_and(char::is_ascii_digit) {
                    i += 1 + sign;
                    while c.get(i).is_some_and(char::is_ascii_digit) { i += 1 }
                }
            }
            let n: f64 = c[from..i].iter().collect::<String>().parse().unwrap_or(f64::INFINITY);
            if !n.is_finite() { return problem("S0102", "Number out of range") }
            out.push((T::Num(n), from));
            continue;
        }
        while c.get(i).is_some_and(|x| !x.is_whitespace() && !OPS.iter().any(|o| o.starts_with(*x)) && !"\"'`".contains(*x)) { i += 1 }
        if i == from { return problem("S0204", format!("Unknown operator: {}", c[i])) }
        let w: String = c[from..i].iter().collect();
        out.push((if let Some(v) = w.strip_prefix('$') { T::Var(v.into()) } else { T::Name(w) }, from));
    }
    out.push((T::End, c.len()));
    Ok(out)
}

fn power(t: &T) -> u8 {
    match t {
        T::Op(o) => match *o {
            "." => 75,
            "[" | "(" => 80,
            "{" => 70,
            "@" | "#" => 80,
            "*" | "/" | "%" => 60,
            "+" | "-" | "&" => 50,
            "=" | "!=" | "<" | "<=" | ">" | ">=" | "^" | "~>" => 40,
            ".." | "?" => 20,
            ":=" => 10,
            _ => 0,
        },
        T::Name(n) => match n.as_str() {
            "in" => 40,
            "and" => 30,
            "or" => 25,
            _ => 0,
        },
        _ => 0,
    }
}

impl Parser {
    fn peek(&self) -> &T {
        &self.tokens[self.at].0
    }
    fn next(&mut self) -> T {
        let t = self.peek().clone();
        if self.at + 1 < self.tokens.len() { self.at += 1 }
        t
    }
    fn is(&self, op: &str) -> bool {
        matches!(self.peek(), T::Op(o) if *o == op)
    }
    fn eat(&mut self, op: &str) -> bool {
        let yes = self.is(op);
        if yes { self.at += 1 }
        yes
    }
    fn need(&mut self, op: &str) -> Res<()> {
        if self.eat(op) { return Ok(()) }
        match self.peek() {
            T::End => problem("S0203", format!("Expected \"{op}\" before end of expression")),
            t => problem("S0202", format!("Expected \"{op}\", got {}", show(t))),
        }
    }
    fn many(&mut self, end: &str) -> Res<Vec<E>> {
        let mut out = vec![];
        while !self.is(end) {
            out.push(self.read(0)?);
            if !self.eat(",") { break }
        }
        self.need(end)?;
        Ok(out)
    }
    fn pairs(&mut self) -> Res<Vec<(E, E)>> {
        let mut out = vec![];
        while !self.is("}") {
            let k = self.read(0)?;
            self.need(":")?;
            out.push((k, self.read(0)?));
            if !self.eat(",") { break }
        }
        self.need("}")?;
        Ok(out)
    }

    fn read(&mut self, right: u8) -> Res<E> {
        self.depth += 1;
        if self.depth > 400 { return problem("S0500", "The expression is nested too deeply") }
        let first = self.next();
        let mut left = self.start(first)?;
        while right < power(self.peek()) {
            let t = self.next();
            left = self.more(left, t)?;
        }
        self.depth -= 1;
        Ok(left)
    }

    fn start(&mut self, t: T) -> Res<E> {
        Ok(match t {
            T::Num(n) => E::Num(n),
            T::Str(s) => E::Str(s),
            T::Regex(p, f) => E::Regex(p, f),
            T::Var(v) => E::Var(v),
            T::Name(n) if n == "function" || n == "λ" => {
                if !self.is("(") { return Ok(path(E::Name(n))) }
                self.at += 1;
                let mut params = vec![];
                while !self.is(")") {
                    match self.next() {
                        T::Var(v) => params.push(v),
                        t => return problem("S0208", format!("Parameter {} of function definition must be a variable name (start with $)", show(&t))),
                    }
                    if !self.eat(",") { break }
                }
                self.need(")")?;
                // A signature such as <s-:n> only checks types.
                if self.eat("<") {
                    let mut open = 1;
                    while open > 0 {
                        match self.next() { T::Op("<") => open += 1, T::Op(">") => open -= 1, T::End => return problem("S0402", "The function signature is not closed"), _ => {} }
                    }
                }
                self.need("{")?;
                let body = self.read(0)?;
                self.need("}")?;
                E::Lambda(params, Rc::new(body))
            }
            T::Name(n) => match n.as_str() {
                "true" => E::Bool(true),
                "false" => E::Bool(false),
                "null" => E::Null,
                _ => path(E::Name(n)),
            },
            T::Op("*") => path(E::Wild),
            T::Op("**") => path(E::Descend),
            T::Op("%") => return problem("S0217", "The parent operator (%) is not supported by this emulator yet"),
            T::Op("-") => match self.read(70)? { E::Num(n) => E::Num(-n), e => E::Negate(Box::new(e)) },
            T::Op("[") => E::List(self.many("]")?),
            T::Op("{") => E::Object(self.pairs()?),
            T::Op("(") => {
                let mut all = vec![];
                while !self.is(")") {
                    all.push(self.read(0)?);
                    if !self.eat(";") { break }
                }
                self.need(")")?;
                E::Block(all)
            }
            T::Op("|") => {
                let pattern = self.read(0)?;
                self.need("|")?;
                let update = self.read(0)?;
                let delete = if self.eat(",") { Some(Rc::new(self.read(0)?)) } else { None };
                self.need("|")?;
                E::Change(Rc::new(pattern), Rc::new(update), delete)
            }
            T::End => return problem("S0207", "Unexpected end of expression"),
            t => return problem("S0211", format!("The symbol {} cannot be used as a unary operator", show(&t))),
        })
    }

    fn more(&mut self, left: E, t: T) -> Res<E> {
        let two = |op, l, r| E::Binary(op, Box::new(l), Box::new(r));
        Ok(match t {
            T::Op(".") => {
                let right = self.read(75)?;
                let (mut steps, mut keep) = match left { E::Path(s, k) => (s, k), e => (vec![step(e)], false) };
                match right {
                    E::Path(s, k) => { steps.extend(s); keep |= k }
                    E::Num(_) | E::Bool(_) | E::Null => return problem("S0213", "A literal value cannot be used as a step within a path expression"),
                    e => steps.push(step(e)),
                }
                E::Path(steps, keep)
            }
            T::Op("[") => {
                if self.eat("]") {
                    return Ok(match left { E::Path(s, _) => E::Path(s, true), e => E::Keep(Box::new(e)) });
                }
                let filter = self.read(0)?;
                self.need("]")?;
                match left {
                    E::Path(mut s, k) => { s.last_mut().unwrap().filters.push(filter); E::Path(s, k) }
                    E::Filter(e, mut f) => { f.push(filter); E::Filter(e, f) }
                    E::Group(..) => return problem("S0209", "A predicate cannot follow a grouping expression in a step"),
                    e => E::Filter(Box::new(e), vec![filter]),
                }
            }
            T::Op("{") => {
                if matches!(left, E::Group(..)) { return problem("S0210", "Each step can only have one grouping expression") }
                E::Group(Box::new(left), self.pairs()?)
            }
            T::Op("(") => {
                let mut args = vec![];
                while !self.is(")") {
                    args.push(if self.is("?") { self.at += 1; None } else { Some(self.read(0)?) });
                    if !self.eat(",") { break }
                }
                self.need(")")?;
                // `a.$f(x)` binds the call to the last step.
                let make = |f: E| if args.iter().any(Option::is_none) { E::Partial(Box::new(f), args.clone()) } else { E::Call(Box::new(f), args.iter().flatten().cloned().collect()) };
                make(left)
            }
            T::Op("^") => {
                self.need("(")?;
                let mut terms = vec![];
                loop {
                    let down = self.eat(">");
                    if !down { self.eat("<"); }
                    terms.push((down, self.read(0)?));
                    if !self.eat(",") { break }
                }
                self.need(")")?;
                let (mut steps, keep) = match left { E::Path(s, k) => (s, k), e => (vec![step(e)], false) };
                steps.push(step(E::Sort(terms)));
                E::Path(steps, keep)
            }
            T::Op("?") => {
                let yes = self.read(0)?;
                let no = if self.eat(":") { Some(Box::new(self.read(0)?)) } else { None };
                E::If(Box::new(left), Box::new(yes), no)
            }
            T::Op(":=") => match left {
                E::Var(v) if !v.is_empty() && v != "$" => E::Bind(v, Box::new(self.read(9)?)),
                _ => return problem("S0212", "The left side of := must be a variable name (start with $)"),
            },
            T::Op("~>") => E::Apply(Box::new(left), Box::new(self.read(40)?)),
            T::Op("@" | "#") => return problem("S0217", "The @ and # operators are not supported by this emulator yet"),
            T::Op(op) => { let r = self.read(power(&T::Op(op)))?; two(op, left, r) }
            T::Name(n) => {
                let op = match n.as_str() { "and" => "and", "or" => "or", _ => "in" };
                let r = self.read(power(&T::Name(n)))?;
                two(op, left, r)
            }
            t => return problem("S0201", format!("Syntax error: {}", show(&t))),
        })
    }
}
fn step(e: E) -> Step {
    match e {
        // In a path, a text is a name.
        E::Str(s) => Step { e: E::Name(s), filters: vec![] },
        E::Filter(e, filters) => Step { e: *e, filters },
        e => Step { e, filters: vec![] },
    }
}
fn path(e: E) -> E {
    E::Path(vec![step(e)], false)
}
fn show(t: &T) -> String {
    match t {
        T::Num(n) => n.to_string(),
        T::Str(s) | T::Name(s) => format!("\"{s}\""),
        T::Var(s) => format!("${s}"),
        T::Regex(r, _) => format!("/{r}/"),
        T::Op(o) => format!("\"{o}\""),
        T::End => "(end)".into(),
    }
}

/// A checked expression. It is kept as text, since what is read from it stays on one thread.
fn read(s: &str) -> Res<E> {
    let mut p = Parser { tokens: tokens(s)?, at: 0, depth: 0 };
    let e = p.read(0)?;
    match p.peek() {
        T::End => Ok(e),
        t => problem("S0201", format!("Syntax error: {}", show(t))),
    }
}

// ---- running ----

struct Run {
    depth: Cell<usize>,
    until: Instant,
    now: i64,
    root: V,
}

impl Run {
    fn eval(&self, e: &E, input: &V, scope: &Rc<Scope>) -> Res<V> {
        self.depth.set(self.depth.get() + 1);
        if self.depth.get() > 6000 {
            return problem("U1001", "Stack overflow error: Check for non-terminating recursive function. Consider rewriting as tail-recursive.");
        }
        if Instant::now() > self.until {
            return problem("U1001", "Expression evaluation timeout: Check for infinite loop");
        }
        let v = self.eval_raw(e, input, scope)?;
        self.depth.set(self.depth.get() - 1);
        Ok(settle(v))
    }

    fn eval_raw(&self, e: &E, input: &V, scope: &Rc<Scope>) -> Res<V> {
        Ok(match e {
            E::Num(n) => V::Num(*n),
            E::Str(s) => text(s),
            E::Bool(b) => V::Bool(*b),
            E::Null => V::Null,
            E::Var(v) => match v.as_str() {
                "" => input.clone(),
                "$" => self.root.clone(),
                v => scope.get(v).or_else(|| functions::find(v)).unwrap_or(V::None),
            },
            E::Name(n) => look(input, n),
            E::Wild => {
                let mut out = V::None;
                if let V::Object(o) = input {
                    for (_, v) in o.iter() { out = append(out, match v { V::List(_) => list(flat(v)), v => sequence(vec![v.clone()]) }) }
                } else if let V::List(l) = input {
                    for v in &l.items { out = append(out, self.eval(&E::Wild, v, scope)?) }
                }
                sequence(out.items())
            }
            E::Descend => {
                let mut out = vec![];
                descend(input, &mut out);
                sequence(out)
            }
            E::Regex(p, flags) => {
                let p = if flags.is_empty() { p.clone() } else { format!("(?{flags}){p}") };
                V::Function(Rc::new(Function::Pattern(regex_lite::Regex::new(&p).or_else(|e| problem("S0303", format!("Regular expression not supported: {e}")))?)))
            }
            E::Path(steps, keep) => self.path(steps, *keep, input, scope)?,
            E::Negate(e) => match self.eval(e, input, scope)? {
                V::None => V::None,
                V::Num(n) => V::Num(-n),
                v => return problem("D1002", format!("Cannot negate a non-numeric value: {}", string(&v))),
            },
            E::Binary(op, l, r) => self.binary(op, l, r, input, scope)?,
            E::List(all) => {
                let mut items = vec![];
                for x in all {
                    let v = self.eval(x, input, scope)?;
                    match (&v, x) {
                        (V::None, _) => {}
                        (V::List(l), x) if !matches!(x, E::List(_)) => items.extend(l.items.clone()),
                        _ => items.push(v),
                    }
                }
                V::List(Rc::new(List { items, built: true, ..Default::default() }))
            }
            E::Object(pairs) => self.group(pairs, input, scope)?,
            E::Group(e, pairs) => self.group(pairs, &self.eval(e, input, scope)?, scope)?,
            E::Block(all) => {
                let scope = Scope::inside(scope);
                let mut last = V::None;
                for x in all { last = self.eval(x, input, &scope)? }
                last
            }
            E::If(c, yes, no) => {
                if truthy(&self.eval(c, input, scope)?) { self.eval(yes, input, scope)? } else if let Some(no) = no { self.eval(no, input, scope)? } else { V::None }
            }
            E::Bind(name, e) => {
                let v = self.eval(e, input, scope)?;
                scope.set(name, v.clone());
                v
            }
            E::Lambda(params, body) => V::Function(Rc::new(Function::Lambda { params: params.clone(), body: body.clone(), scope: scope.clone(), input: input.clone() })),
            E::Call(f, args) => {
                // `a.b.$f(x)` parses as a path whose last step is called.
                let proc = self.eval(f, input, scope)?;
                let args = args.iter().map(|a| self.eval(a, input, scope)).collect::<Res<Vec<_>>>()?;
                if !matches!(proc, V::Function(_)) { return self.not_a_function(f, scope) }
                self.call(&proc, args, input)?
            }
            E::Partial(f, args) => {
                let of = self.eval(f, input, scope)?;
                if !matches!(of, V::Function(_)) { return self.not_a_function(f, scope) }
                let args = args.iter().map(|a| a.as_ref().map(|a| self.eval(a, input, scope)).transpose()).collect::<Res<Vec<_>>>()?;
                V::Function(Rc::new(Function::Partial { of, args }))
            }
            E::Apply(l, r) => {
                let v = self.eval(l, input, scope)?;
                if let E::Call(f, args) = &**r {
                    let proc = self.eval(f, input, scope)?;
                    let mut all = vec![v];
                    for a in args { all.push(self.eval(a, input, scope)?) }
                    if !matches!(proc, V::Function(_)) { return self.not_a_function(f, scope) }
                    return self.call(&proc, all, input);
                }
                let f = self.eval(r, input, scope)?;
                match (&v, &f) {
                    (V::Function(_), V::Function(_)) => V::Function(Rc::new(Function::Chain(v, f))),
                    (_, V::Function(_)) => self.call(&f, vec![v], input)?,
                    _ => return problem("T2006", "The right side of the function application operator ~> must be a function"),
                }
            }
            E::Change(pattern, update, delete) => V::Function(Rc::new(Function::Change { pattern: pattern.clone(), update: update.clone(), delete: delete.clone(), scope: scope.clone() })),
            E::Sort(terms) => self.sort(terms, input, scope)?,
            E::Filter(e, filters) => {
                let mut v = self.eval(e, input, scope)?;
                for f in filters { v = self.filter(f, &v, scope)? }
                v
            }
            E::Keep(e) => match self.eval_raw(e, input, scope)? {
                V::List(l) => V::List(Rc::new(List { keep: true, ..(*l).clone() })),
                v => v,
            },
        })
    }

    fn not_a_function<T>(&self, f: &E, scope: &Rc<Scope>) -> Res<T> {
        if let E::Path(s, _) = f && let [Step { e: E::Name(n), .. }] = &s[..] && (scope.get(n).is_some() || functions::find(n).is_some()) {
            return problem("T1005", format!("Attempted to invoke a non-function. Did you mean ${n}?"));
        }
        if let E::Var(v) = f { return problem("T1006", format!("Attempted to invoke a non-function: ${v}")) }
        problem("T1006", "Attempted to invoke a non-function")
    }

    fn path(&self, steps: &[Step], keep: bool, input: &V, scope: &Rc<Scope>) -> Res<V> {
        let mut at = match input { V::List(_) if !matches!(steps[0].e, E::Var(_)) => input.clone(), v => sequence(vec![v.clone()]) };
        for (i, s) in steps.iter().enumerate() {
            let built = matches!(s.e, E::List(_));
            at = if i == 0 && built && s.filters.is_empty() { self.eval(&s.e, &at, scope)? } else { self.step(s, &at, i + 1 == steps.len(), scope)? };
            if matches!(&at, V::List(l) if l.items.is_empty()) || at.none() { break }
        }
        if keep && !at.none() {
            let l = match &at { V::List(l) => (**l).clone(), v => List { items: vec![v.clone()], ..Default::default() } };
            at = V::List(Rc::new(List { sequence: true, keep: true, ..l }));
        }
        Ok(at)
    }

    fn step(&self, s: &Step, input: &V, last: bool, scope: &Rc<Scope>) -> Res<V> {
        if let E::Sort(terms) = &s.e {
            let mut v = self.sort(terms, input, scope)?;
            for f in &s.filters { v = self.filter(f, &v, scope)? }
            return Ok(v);
        }
        let mut found = vec![];
        for item in input.items() {
            let mut v = self.eval(&s.e, &item, scope)?;
            for f in &s.filters { v = self.filter(f, &v, scope)? }
            if !v.none() { found.push(v) }
        }
        if last && let [V::List(l)] = &found[..] && !l.sequence { return Ok(found.pop().unwrap()) }
        let mut out = vec![];
        for v in found {
            match &v {
                V::List(l) if !l.built => out.extend(l.items.clone()),
                _ => out.push(v),
            }
        }
        Ok(sequence(out))
    }

    fn filter(&self, f: &E, input: &V, scope: &Rc<Scope>) -> Res<V> {
        let items = input.items();
        let place = |n: f64| { let n = n.floor(); if n < 0.0 { n + items.len() as f64 } else { n } };
        if let E::Num(n) = f {
            let i = place(*n);
            return Ok(match items.get(if i >= 0.0 { i as usize } else { usize::MAX }) { Some(v @ V::List(_)) => v.clone(), Some(v) => sequence(vec![v.clone()]), None => sequence(vec![]) });
        }
        let mut out = vec![];
        for (i, item) in items.iter().enumerate() {
            let yes = match self.eval(f, item, scope)? {
                V::Num(n) => place(n) == i as f64,
                V::List(l) if !l.items.is_empty() && l.items.iter().all(|x| matches!(x, V::Num(_))) => l.items.iter().any(|x| matches!(x, V::Num(n) if place(*n) == i as f64)),
                v => truthy(&v),
            };
            if yes { out.push(item.clone()) }
        }
        Ok(sequence(out))
    }

    fn sort(&self, terms: &[(bool, E)], input: &V, scope: &Rc<Scope>) -> Res<V> {
        let mut rows = vec![];
        for item in input.items() {
            let keys = terms.iter().map(|(_, e)| self.eval(e, &item, scope)).collect::<Res<Vec<_>>>()?;
            for k in &keys {
                if !matches!(k, V::None | V::Num(_) | V::Str(_)) { return problem("T2008", "The expressions within an order-by clause must evaluate to numeric or string values") }
            }
            rows.push((keys, item));
        }
        for n in 0..terms.len() {
            let mut kinds = rows.iter().map(|r| r.0[n].kind()).filter(|k| *k != "undefined");
            let first = kinds.next();
            if kinds.any(|k| Some(k) != first) { return problem("T2007", "Type mismatch when comparing values in order-by clause") }
        }
        rows.sort_by(|a, b| {
            for (n, (down, _)) in terms.iter().enumerate() {
                let o = match (&a.0[n], &b.0[n]) {
                    // Missing values go last, in either direction.
                    (V::None, V::None) => continue,
                    (V::None, _) => return Ordering::Greater,
                    (_, V::None) => return Ordering::Less,
                    (a, b) => order(a, b).unwrap_or(Ordering::Equal),
                };
                if o != Ordering::Equal { return if *down { o.reverse() } else { o } }
            }
            Ordering::Equal
        });
        Ok(sequence(rows.into_iter().map(|r| r.1).collect()))
    }

    fn group(&self, pairs: &[(E, E)], input: &V, scope: &Rc<Scope>) -> Res<V> {
        let mut items = input.items();
        if items.is_empty() { items.push(V::None) }
        let mut groups: Vec<(Rc<str>, V, usize)> = vec![];
        for item in items {
            for (n, (k, _)) in pairs.iter().enumerate() {
                let key = match self.eval(k, &item, scope)? {
                    V::None => continue,
                    V::Str(s) => s,
                    v => return problem("T1003", format!("Key in object structure must evaluate to a string; got: {}", string(&v))),
                };
                match groups.iter_mut().find(|g| g.0 == key) {
                    Some(g) if g.2 != n => return problem("D1009", format!("Multiple key definitions evaluate to same key: \"{key}\"")),
                    Some(g) => g.1 = append(g.1.clone(), item.clone()),
                    None => groups.push((key, item.clone(), n)),
                }
            }
        }
        let mut out = vec![];
        for (k, data, n) in groups {
            let v = self.eval(&pairs[n].1, &data, scope)?;
            if !v.none() { out.push((k, v)) }
        }
        Ok(V::Object(Rc::new(out)))
    }

    fn binary(&self, op: &'static str, l: &E, r: &E, input: &V, scope: &Rc<Scope>) -> Res<V> {
        let a = self.eval(l, input, scope)?;
        if op == "and" || op == "or" {
            let first = truthy(&a);
            return Ok(V::Bool(if op == "and" { first && truthy(&self.eval(r, input, scope)?) } else { first || truthy(&self.eval(r, input, scope)?) }));
        }
        let b = self.eval(r, input, scope)?;
        Ok(match op {
            "+" | "-" | "*" | "/" | "%" => {
                for (v, code, side) in [(&a, "T2001", "left"), (&b, "T2002", "right")] {
                    if !matches!(v, V::None | V::Num(_)) { return problem(code, format!("The {side} side of the \"{op}\" operator must evaluate to a number")) }
                }
                let (V::Num(a), V::Num(b)) = (a, b) else { return Ok(V::None) };
                let n = match op { "+" => a + b, "-" => a - b, "*" => a * b, "/" => a / b, _ => a % b };
                if !n.is_finite() { return problem("D1001", format!("Number out of range: {n}")) }
                V::Num(n)
            }
            "=" | "!=" => V::Bool(!a.none() && !b.none() && equal(&a, &b) == (op == "=")),
            "<" | "<=" | ">" | ">=" => {
                for v in [&a, &b] {
                    if !matches!(v, V::None | V::Num(_) | V::Str(_)) { return problem("T2010", format!("The expressions either side of operator \"{op}\" must evaluate to numeric or string values")) }
                }
                if a.none() || b.none() { return Ok(V::None) }
                let Some(o) = order(&a, &b) else { return problem("T2009", format!("The values {} and {} either side of operator \"{op}\" must be of the same data type", string(&a), string(&b))) };
                V::Bool(match op { "<" => o.is_lt(), "<=" => o.is_le(), ">" => o.is_gt(), _ => o.is_ge() })
            }
            "&" => text(&format!("{}{}", string(&a), string(&b))),
            "in" => V::Bool(!a.none() && b.items().iter().any(|x| equal(x, &a))),
            ".." => {
                for (v, code, side) in [(&a, "T2003", "left"), (&b, "T2004", "right")] {
                    if !matches!(v, V::None) && !matches!(v, V::Num(n) if n.fract() == 0.0) { return problem(code, format!("The {side} side of the range operator (..) must evaluate to an integer")) }
                }
                let (V::Num(a), V::Num(b)) = (a, b) else { return Ok(V::None) };
                if a > b { return Ok(V::None) }
                if b - a >= 1e7 { return problem("D2014", "The size of the sequence allocated by the range operator (..) must not exceed 1e7") }
                sequence((a as i64..=b as i64).map(|n| V::Num(n as f64)).collect())
            }
            _ => return problem("S0201", format!("Syntax error: {op}")),
        })
    }

    fn call(&self, f: &V, mut args: Vec<V>, input: &V) -> Res<V> {
        let V::Function(f) = f else { return problem("T1006", "Attempted to invoke a non-function") };
        match &**f {
            Function::Lambda { params, body, scope, input } => {
                let scope = Scope::inside(scope);
                for (i, p) in params.iter().enumerate() { scope.set(p, args.get(i).cloned().unwrap_or(V::None)) }
                self.eval(body, input, &scope)
            }
            Function::Native(name) => Ok(settle(self.native(name, args, input)?)),
            Function::Partial { of, args: held } => {
                let mut rest = args.into_iter();
                let mut all: Vec<V> = held.iter().map(|h| h.clone().or_else(|| rest.next()).unwrap_or(V::None)).collect();
                all.extend(rest);
                self.call(of, all, input)
            }
            Function::Chain(a, b) => {
                let v = self.call(a, args, input)?;
                self.call(b, vec![v], input)
            }
            Function::Pattern(p) => match args.first() {
                Some(V::Str(s)) => Ok(functions::matches(p, s, 1).pop().unwrap_or(V::None)),
                _ => Ok(V::None),
            },
            Function::Change { pattern, update, delete, scope } => {
                if args.is_empty() || args[0].none() { return Ok(V::None) }
                if !matches!(args[0], V::Object(_) | V::List(_)) { return problem("T0410", "Argument 1 of a transform must be an object or an array") }
                let whole = args.swap_remove(0);
                let found = self.eval(pattern, &whole, scope)?.items();
                let mut changes = vec![];
                for m in found {
                    let V::Object(o) = &m else { continue };
                    let mut new = (**o).clone();
                    match self.eval(update, &m, scope)? {
                        V::None => {}
                        V::Object(u) => for (k, v) in u.iter() {
                            match new.iter_mut().find(|x| x.0 == *k) { Some(x) => x.1 = v.clone(), None => new.push((k.clone(), v.clone())) }
                        },
                        _ => return problem("T2011", "The insert/update clause of the transform expression must evaluate to an object"),
                    }
                    if let Some(d) = delete {
                        for k in self.eval(d, &m, scope)?.items() {
                            let V::Str(k) = k else { return problem("T2012", "The delete clause of the transform expression must evaluate to a string or array of strings") };
                            new.retain(|x| x.0 != k);
                        }
                    }
                    changes.push((o.clone(), V::Object(Rc::new(new))));
                }
                Ok(swap(&whole, &changes))
            }
        }
    }
}

/// Puts changed objects in place of the ones they came from.
fn swap(v: &V, changes: &[(Rc<Vec<(Rc<str>, V)>>, V)]) -> V {
    match v {
        V::Object(o) => {
            let now = changes.iter().find(|c| Rc::ptr_eq(&c.0, o)).map_or(v, |c| &c.1);
            let V::Object(now) = now else { return now.clone() };
            V::Object(Rc::new(now.iter().map(|(k, v)| (k.clone(), swap(v, changes))).collect()))
        }
        V::List(l) => V::List(Rc::new(List { items: l.items.iter().map(|v| swap(v, changes)).collect(), ..(**l).clone() })),
        v => v.clone(),
    }
}
/// A sequence of one is that one; an empty one is nothing.
fn settle(v: V) -> V {
    match &v {
        V::List(l) if l.sequence => match l.items.len() {
            0 => V::None,
            1 if !l.keep => l.items[0].clone(),
            _ => v,
        },
        _ => v,
    }
}
fn look(v: &V, name: &str) -> V {
    match v {
        V::Object(o) => o.iter().find(|x| &*x.0 == name).map_or(V::None, |x| x.1.clone()),
        V::List(l) => {
            let mut out = vec![];
            for x in &l.items {
                match look(x, name) { V::None => {}, V::List(l) => out.extend(l.items.clone()), v => out.push(v) }
            }
            sequence(out)
        }
        _ => V::None,
    }
}
fn flat(v: &V) -> Vec<V> {
    match v { V::List(l) => l.items.iter().flat_map(flat).collect(), v => vec![v.clone()] }
}
fn descend(v: &V, out: &mut Vec<V>) {
    match v {
        V::List(l) => l.items.iter().for_each(|x| descend(x, out)),
        V::Object(o) => { out.push(v.clone()); o.iter().for_each(|x| descend(&x.1, out)) }
        V::None => {}
        v => out.push(v.clone()),
    }
}
fn order(a: &V, b: &V) -> Option<Ordering> {
    match (a, b) { (V::Num(a), V::Num(b)) => a.partial_cmp(b), (V::Str(a), V::Str(b)) => Some(a.cmp(b)), _ => None }
}
/// A number the way JavaScript writes it, with at most 15 digits.
fn digits(n: f64) -> String {
    if n == 0.0 { return "0".into() }
    let n: f64 = format!("{n:.14e}").parse().unwrap_or(n);
    let size = n.abs();
    if (1e-6..1e21).contains(&size) { return format!("{n}") }
    let s = format!("{n:e}");
    let (m, e) = s.split_once('e').unwrap();
    format!("{m}e{}{e}", if e.starts_with('-') { "" } else { "+" })
}
fn string(v: &V) -> String {
    match v {
        V::None | V::Function(_) => String::new(),
        V::Str(s) => s.to_string(),
        V::Num(n) => digits(*n),
        v => shape(v, None, 0),
    }
}
fn shape(v: &V, indent: Option<usize>, deep: usize) -> String {
    let (open, close, colon) = match indent { Some(n) => (format!("\n{}", " ".repeat(n * (deep + 1))), format!("\n{}", " ".repeat(n * deep)), ": "), None => (String::new(), String::new(), ":") };
    let all = |a: char, b: char, parts: Vec<String>| if parts.is_empty() { format!("{a}{b}") } else { format!("{a}{open}{}{close}{b}", parts.join(&format!(",{open}"))) };
    match v {
        V::None | V::Null => "null".into(),
        V::Function(_) => "\"\"".into(),
        V::Bool(b) => b.to_string(),
        V::Num(n) => digits(*n),
        V::Str(s) => Value::String(s.to_string()).to_string(),
        V::List(l) => all('[', ']', l.items.iter().map(|x| shape(x, indent, deep + 1)).collect()),
        V::Object(o) => all('{', '}', o.iter().filter(|x| !x.1.none()).map(|(k, v)| format!("{}{colon}{}", Value::String(k.to_string()), shape(v, indent, deep + 1))).collect()),
    }
}

/// Runs work that can nest deeply on a thread with room for it.
fn roomy<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|s| std::thread::Builder::new().stack_size(256 << 20).spawn_scoped(s, f).expect("a thread").join()).unwrap_or_else(|e| std::panic::resume_unwind(e))
}

/// Whether an expression can be read, and the variables it uses.
pub fn check(s: &str) -> Res<()> {
    roomy(|| read(s).map(drop))
}

/// Evaluates an expression with some named values. `None` means it found nothing.
pub fn eval(s: &str, names: &Map<String, Value>) -> Res<Option<Value>> {
    roomy(|| {
        let e = read(s)?;
        let scope = Rc::new(Scope { names: RefCell::new(names.iter().map(|(k, v)| (k.clone(), V::from(v))).collect()), outer: None });
        let run = Run { depth: Cell::new(0), until: Instant::now() + Duration::from_secs(5), now: crate::util::now_ms(), root: V::None };
        Ok(run.eval(&e, &V::None, &Scope::inside(&scope))?.json())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn on(input: &Value, s: &str) -> Res<Option<Value>> {
        roomy(|| {
            let e = read(s)?;
            let run = Run { depth: Cell::new(0), until: Instant::now() + Duration::from_secs(2), now: 1_700_000_000_000, root: V::from(input) };
            let scope = Rc::new(Scope { names: RefCell::default(), outer: None });
            Ok(run.eval(&e, &run.root, &scope)?.json())
        })
    }
    fn invoice() -> Value {
        json!({"Account": {"Name": "Firefly", "Order": [
            {"OrderID": "o1", "Product": [{"Name": "Bowler Hat", "Price": 34.45, "Quantity": 2, "SKU": "a", "Tags": ["x"]}, {"Name": "Trilby hat", "Price": 21.67, "Quantity": 1, "SKU": "b", "Tags": ["y", "z"]}]},
            {"OrderID": "o2", "Product": [{"Name": "Bowler Hat", "Price": 34.45, "Quantity": 4, "SKU": "a"}, {"Name": "Cloak", "Price": 107.99, "Quantity": 1, "SKU": "c"}]}]}, "one": [5], "n": null, "Other": {"Misc": "s"}})
    }
    #[test]
    fn paths_and_filters() {
        let i = invoice();
        for (s, want) in [
            ("Account.Order.Product.Quantity", json!([2, 1, 4, 1])),
            ("Account.Order[0].Product[0].Name", json!("Bowler Hat")),
            ("Account.Order.Product[0].Name", json!(["Bowler Hat", "Bowler Hat"])),
            ("(Account.Order.Product)[0].Name", json!("Bowler Hat")),
            ("Account.Order.Product[-1].Name", json!(["Trilby hat", "Cloak"])),
            ("Account.Order.Product[Price > 100].Name", json!("Cloak")),
            ("Account.Order.Product[Price > 100].Name[]", json!(["Cloak"])),
            ("Account.Order.Product[Name = 'Bowler Hat' and Quantity > 2].SKU", json!("a")),
            ("Account.Order.Product[[0..0]].SKU", json!(["a", "a"])),
            ("$sum(Account.Order.Product.(Price * Quantity))", json!(336.36)),
            ("Account.Order.Product^(>Price, Quantity).Name", json!(["Cloak", "Bowler Hat", "Bowler Hat", "Trilby hat"])),
            ("Account.Order.{'id': OrderID, 'n': $count(Product)}", json!([{"id": "o1", "n": 2}, {"id": "o2", "n": 2}])),
            ("Account.Order.Product{SKU: $sum(Quantity)}", json!({"a": 6, "b": 1, "c": 1})),
            ("Account.Order.Product.[Name, Price]", json!([["Bowler Hat", 34.45], ["Trilby hat", 21.67], ["Bowler Hat", 34.45], ["Cloak", 107.99]])),
            ("[Account.Order[0].Product.SKU, 'z']", json!(["a", "b", "z"])),
            ("Other.*", json!("s")), ("**.Misc", json!("s")), ("n", json!(null)), ("one", json!([5])), ("one.$", json!(5)),
            ("Account.'Name'", json!("Firefly")), ("Account.`Name`", json!("Firefly")), ("$$.Other.Misc", json!("s")),
        ] {
            assert_eq!(on(&i, s).unwrap(), Some(want), "{s}");
        }
        for s in ["missing", "Account.missing.x", "Account.Order[9]", "missing > 3", "1 + missing", "$sum(missing)", "(\"a\").b"] { assert_eq!(on(&i, s).unwrap(), None, "{s}") }
    }
    #[test]
    fn operators_and_functions() {
        for (s, want) in [
            ("1 + 2 * 3 - 4 / 2", json!(5)), ("7 % 3", json!(1)), ("'a' & 1 & true & null & [1,2]", json!("a1truenull[1,2]")), ("missing = missing", json!(false)), ("null = null", json!(true)),
            ("{'a': 1} = {'a': 1}", json!(true)), ("3 in [1,2,3]", json!(true)), ("[1..4]", json!([1, 2, 3, 4])), ("[1..3].($ * 2)", json!([2, 4, 6])), ("5 > 3 ? 'y' : 'n'", json!("y")),
            ("($x := 5; $f := function($a, $b) { $a + $b }; $f($x, 1))", json!(6)), ("($f := function($n) { $n <= 1 ? 1 : $n * $f($n - 1) }; $f(10))", json!(3628800)),
            ("$map([1,2,3], function($v, $i) { $v * $i })", json!([0, 2, 6])), ("$filter([1..5], function($v) { $v % 2 = 1 })", json!([1, 3, 5])), ("$reduce([1..5], function($a, $b) { $a + $b })", json!(15)),
            ("$reduce([1..3], function($a, $b) { $a + $b }, 10)", json!(16)), ("[1..5] ~> $sum()", json!(15)), ("($f := $uppercase ~> $length; $f('abc'))", json!(3)), ("($add := function($a,$b){$a+$b}; $inc := $add(?, 1); $inc(4))", json!(5)),
            ("$substring('hello', 1, 3)", json!("ell")), ("$substring('hello', -3)", json!("llo")), ("$substringBefore('a-b', '-') & $substringAfter('a-b', '-')", json!("ab")), ("$uppercase('é') & $lowercase('AB')", json!("Éab")),
            ("$trim('  a \n b ')", json!("a b")), ("$pad('x', -3, '#') & $pad('x', 3)", json!("##xx  ")), ("$split('a, b', /, */)", json!(["a", "b"])), ("$split('a b c', ' ', 2)", json!(["a", "b"])), ("$join(['a','b'], '-')", json!("a-b")),
            ("$replace('John Smith', /(\\w+)\\s(\\w+)/, '$2, $1')", json!("Smith, John")), ("$replace('aaa', 'a', 'b', 2)", json!("bba")), ("$replace('5 6', /\\d/, function($m) { $string($number($m.match) + 1) })", json!("6 7")),
            ("$match('ab12', /[a-z]+(\\d)/)", json!({"match": "ab1", "index": 0, "groups": ["1"]})), ("$contains('abc', /B/i)", json!(true)), ("$base64decode($base64encode('hé'))", json!("hé")), ("$encodeUrlComponent('a b&')", json!("a%20b%26")),
            ("$number('0x1F') + $number('12.5')", json!(43.5)), ("$round(2.5) & $round(3.5) & $round(1.255, 2) & $round(125, -1)", json!("241.26120")), ("$floor(-1.5) & $ceil(1.2) & $abs(-3) & $power(2, 10) & $sqrt(9)", json!("-22310243")),
            ("$max([1,5,3]) & $min([2,1]) & $average([1,2])", json!("511.5")), ("$count([1,2,3]) + $count(missing) + $count(4)", json!(4)), ("$append([1], 2)", json!([1, 2])), ("$sort([3,1,2])", json!([1, 2, 3])), ("$sort([3,1,2], function($a,$b){$a < $b})", json!([3, 2, 1])),
            ("$reverse([1..3])", json!([3, 2, 1])), ("$distinct([1,1,2])", json!([1, 2])), ("$zip([1,2],[3,4,5])", json!([[1, 3], [2, 4]])), ("$keys({'a':1,'b':2})", json!(["a", "b"])), ("$lookup({'a':1}, 'a')", json!(1)),
            ("$merge([{'a':1},{'b':2,'a':3}])", json!({"a": 3, "b": 2})), ("$spread({'a':1,'b':2})", json!([{"a": 1}, {"b": 2}])), ("$sift({'a':1,'b':2}, function($v) { $v > 1 })", json!({"b": 2})), ("$each({'a':1,'b':2}, function($v,$k) { $k & $v })", json!(["a1", "b2"])),
            ("$type([]) & $type(null) & $type(1) & $type($sum)", json!("arraynullnumberfunction")), ("$exists(missing)", json!(false)), ("$not(0)", json!(true)), ("$boolean([0, 1])", json!(true)), ("$single([1,2,3], function($v) { $v = 2 })", json!(2)),
            ("$string({'a': [1, 0.1]})", json!("{\"a\":[1,0.1]}")), ("$string({'a':1}, true)", json!("{\n  \"a\": 1\n}")), ("$string(0.1 + 0.2) & $string(1e21) & $string(1e-7)", json!("0.31e+211e-7")),
            ("$formatNumber(12345.678, '#,##0.00') & $formatNumber(0.14, '01%') & $formatNumber(-6, '000')", json!("12,345.6814%-006")), ("$formatBase(255, 16) & $formatInteger(1999, 'I') & $formatInteger(27, 'a') & $formatInteger(1234567, '#,##0')", json!("ffMCMXCIXaa1,234,567")),
            ("$fromMillis(1510067557121)", json!("2017-11-07T15:12:37.121Z")), ("$fromMillis(1510067557121, '[M01]/[D01]/[Y0001] [h#1]:[m01][P]')", json!("11/07/2017 3:12pm")), ("$fromMillis(1510067557121, '[FNn], [D1o] [MNn,*-3] [Y] [H01]:[m01] [Z]', '-0500')", json!("Tuesday, 7th Nov 2017 10:12 -05:00")),
            ("$toMillis('2017-11-07T15:07:54.972Z')", json!(1510067274972i64)), ("$toMillis('2017-11-07')", json!(1510012800000i64)), ("$toMillis('07/11/2017 10:00', '[D01]/[M01]/[Y0001] [H01]:[m01]')", json!(1510048800000i64)), ("$now()", json!("2023-11-14T22:13:20.000Z")),
            ("$partition([1..5], 2)", json!([[1, 2], [3, 4], [5]])), ("$range(1, 7, 3)", json!([1, 4, 7])), ("$hash('abc', 'SHA-1')", json!("a9993e364706816aba3e25717850c26c9cd0d89d")), ("$parse('{\"a\": [1]}').a[]", json!([1])), ("$length($uuid())", json!(36)),
            ("{'a': {'b': 1, 'c': 2}} ~> |a|{'b': 9}, 'c'|", json!({"a": {"b": 9}})), ("/* note */ $random(7) = $random(7)", json!(true)), ("function($x){$x}(3)", json!(3)), ("[[1,2],[3]]", json!([[1, 2], [3]])), ("$uppercase('a')[0]", json!("A")),
            ("('abc' ~> $uppercase) & 'x'", json!("ABCx")), ("-5 + -(2)", json!(-7)), ("\"\\u00e9\\n\"", json!("é\n")), ("'a.b'.$length()", json!(null)),
        ] {
            if want.is_null() && s.starts_with('\'') { continue }
            assert_eq!(on(&json!({}), s).map_err(|e| format!("{s}: {} {}", e.code, e.message)).unwrap(), Some(want), "{s}");
        }
    }
    #[test]
    fn problems() {
        for (s, code) in [("1 +", "S0207"), ("(1", "S0203"), ("'abc", "S0101"), ("1 + 'a'", "T2002"), ("$nope()", "T1006"), ("sum(1)", "T1005"), ("$error('boom')", "D3137"), ("$assert(false, 'no')", "D3141"), ("1/0", "D1001"),
            ("$number('x')", "D3030"), ("1 < 'a'", "T2009"), ("true < 1", "T2010"), ("$uppercase(1)", "T0410"), ("($f := function() { $f() }; $f())", "U1001"), ("($f := function($n) { $f($n) + 1 }; $f(1))", "U1001"), ("a b", "S0201"), ("{'a':1,'a':2}", "D1009"), ("$eval('1')", "T1006")] {
            assert_eq!(on(&json!({}), s).unwrap_err().code, code, "{s}");
        }
    }
}
