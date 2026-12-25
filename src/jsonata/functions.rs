//! The functions that come with JSONata, and those Step Functions adds.
use super::*;
use base64::{Engine, prelude::BASE64_STANDARD};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use time::OffsetDateTime;

/// Name, how many arguments it takes, and whether a missing first one is taken from the context.
const ALL: &[(&str, usize, usize, bool)] = &[
    ("sum", 1, 1, false), ("count", 1, 1, false), ("max", 1, 1, false), ("min", 1, 1, false), ("average", 1, 1, false),
    ("string", 1, 2, true), ("substring", 2, 3, true), ("substringBefore", 2, 2, true), ("substringAfter", 2, 2, true), ("lowercase", 1, 1, true), ("uppercase", 1, 1, true), ("length", 1, 1, true), ("trim", 1, 1, true),
    ("pad", 2, 3, true), ("match", 2, 3, true), ("contains", 2, 2, true), ("replace", 3, 4, true), ("split", 2, 3, true), ("join", 1, 2, false),
    ("formatNumber", 2, 3, true), ("formatBase", 1, 2, true), ("formatInteger", 2, 2, true), ("parseInteger", 2, 2, true), ("number", 1, 1, true), ("floor", 1, 1, true), ("ceil", 1, 1, true), ("round", 1, 2, true), ("abs", 1, 1, true), ("sqrt", 1, 1, true), ("power", 2, 2, true), ("random", 0, 1, false),
    ("boolean", 1, 1, true), ("not", 1, 1, true), ("map", 2, 2, false), ("zip", 1, 99, false), ("filter", 2, 2, false), ("single", 1, 2, false), ("reduce", 2, 3, false), ("sift", 1, 2, true), ("keys", 1, 1, true), ("lookup", 2, 2, true), ("append", 2, 2, false), ("exists", 1, 1, false), ("spread", 1, 1, true),
    ("merge", 1, 1, false), ("reverse", 1, 1, false), ("each", 1, 2, true), ("error", 0, 1, false), ("assert", 1, 2, false), ("type", 1, 1, false), ("sort", 1, 2, false), ("shuffle", 1, 1, false), ("distinct", 1, 1, false),
    ("base64encode", 1, 1, true), ("base64decode", 1, 1, true), ("encodeUrlComponent", 1, 1, true), ("encodeUrl", 1, 1, true), ("decodeUrlComponent", 1, 1, true), ("decodeUrl", 1, 1, true),
    ("toMillis", 1, 2, true), ("fromMillis", 1, 3, true), ("now", 0, 2, false), ("millis", 0, 0, false),
    ("partition", 2, 2, false), ("range", 3, 3, false), ("hash", 2, 2, false), ("uuid", 0, 0, false), ("parse", 1, 1, false),
];

pub(super) fn find(name: &str) -> Option<V> {
    ALL.iter().find(|f| f.0 == name).map(|f| V::Function(Rc::new(Function::Native(f.0))))
}

fn wrong<T>(name: &str, n: usize) -> Res<T> {
    problem("T0410", format!("Argument {n} of function \"{name}\" does not match function signature"))
}

/// Every match of a pattern, as `$match` describes them.
pub(super) fn matches(p: &regex_lite::Regex, s: &str, limit: usize) -> Vec<V> {
    p.captures_iter(s).take(limit).map(|c| {
        let whole = c.get(0).unwrap();
        let groups = (1..c.len()).map(|i| c.get(i).map_or(V::None, |g| text(g.as_str()))).map(|v| if v.none() { text("") } else { v }).collect();
        V::Object(Rc::new(vec![("match".into(), text(whole.as_str())), ("index".into(), V::Num(s[..whole.start()].encode_utf16().count() as f64)), ("groups".into(), list(groups))]))
    }).collect()
}

/// Rounds half to even, as JSONata does.
fn round(n: f64, places: i32) -> f64 {
    // Going through text avoids errors such as 1.255 * 100 = 125.49999999999999.
    let shift = |n: f64, by: i32| { let s = format!("{n:e}"); let (m, e) = s.split_once('e').unwrap(); format!("{m}e{}", e.parse::<i32>().unwrap_or(0) + by).parse::<f64>().unwrap_or(n) };
    shift(shift(n, places).round_ties_even(), -places)
}

impl Run {
    pub(super) fn native(&self, name: &'static str, mut a: Vec<V>, input: &V) -> Res<V> {
        let (_, min, max, context) = *ALL.iter().find(|f| f.0 == name).unwrap();
        // `$uppercase()` works on the current value, and so does `$substring(2)`.
        if context && a.len() < min { a.insert(0, input.clone()) }
        if a.len() > max { return wrong(name, max + 1) }
        if a.len() < min { return wrong(name, a.len() + 1) }
        let given = a.len();
        a.resize(max.min(4).max(given), V::None);
        // Nothing in, nothing out.
        let quiet = !["count", "exists", "append", "map", "filter", "error", "assert", "random", "zip", "now", "millis", "uuid", "type", "single", "boolean", "not", "merge", "partition", "range", "reduce"].contains(&name);
        if quiet && a.first().is_some_and(V::none) { return Ok(V::None) }
        let str = |n: usize| match &a[n] { V::Str(s) => Ok(s.clone()), _ => wrong(name, n + 1) };
        let num = |n: usize| match &a[n] { V::Num(x) => Ok(*x), _ => wrong(name, n + 1) };
        let nums = || a[0].items().iter().map(|v| match v { V::Num(n) => Ok(*n), _ => problem("T0412", format!("Argument 1 of function \"{name}\" must be an array of numbers")) }).collect::<Res<Vec<f64>>>();
        let func = |n: usize| if matches!(a[n], V::Function(_)) { Ok(&a[n]) } else { wrong(name, n + 1) };
        let chars = |s: &str| s.chars().collect::<Vec<_>>();
        // Functions given to $map and others get only as many arguments as they ask for.
        let ask = |f: &V, mut args: Vec<V>| {
            if let V::Function(x) = f && let Function::Native(n) = **x { args.truncate(ALL.iter().find(|a| a.0 == n).map_or(1, |a| a.1.max(1))) }
            self.call(f, args, input)
        };
        Ok(match name {
            "sum" => V::Num(nums()?.iter().sum()),
            "count" => V::Num(a[0].items().len() as f64),
            "max" => nums()?.into_iter().reduce(f64::max).map_or(V::None, V::Num),
            "min" => nums()?.into_iter().reduce(f64::min).map_or(V::None, V::Num),
            "average" => { let n = nums()?; if n.is_empty() { V::None } else { V::Num(n.iter().sum::<f64>() / n.len() as f64) } }

            "string" => match &a[0] {
                V::Str(_) => a[0].clone(),
                v if truthy(&a[1]) => text(&shape(v, Some(2), 0)),
                v => text(&string(v)),
            },
            "length" => V::Num(chars(&str(0)?).len() as f64),
            "substring" => {
                let c = chars(&str(0)?);
                let n = c.len() as f64;
                let from = num(1)?;
                let from = if n + from < 0.0 { 0.0 } else if from < 0.0 { n + from } else { from.min(n) };
                let to = if a[2].none() { n } else { (from + num(2)?.max(0.0)).min(n) };
                text(&c[from as usize..(to as usize).max(from as usize)].iter().collect::<String>())
            }
            "substringBefore" => { let (s, x) = (str(0)?, str(1)?); text(s.split_once(&*x).map_or(&*s, |p| p.0)) }
            "substringAfter" => { let (s, x) = (str(0)?, str(1)?); text(s.split_once(&*x).map_or(&*s, |p| p.1)) }
            "lowercase" => text(&str(0)?.to_lowercase()),
            "uppercase" => text(&str(0)?.to_uppercase()),
            "trim" => text(&str(0)?.split_whitespace().collect::<Vec<_>>().join(" ")),
            "pad" => {
                let (s, width) = (str(0)?, num(1)?);
                let fill = if a[2].none() { vec![' '] } else { chars(&str(2)?) };
                let missing = (width.abs() as usize).saturating_sub(s.chars().count());
                let p: String = fill.iter().cycle().take(if fill.is_empty() { 0 } else { missing }).collect();
                text(&if width < 0.0 { format!("{p}{s}") } else { format!("{s}{p}") })
            }
            "match" | "contains" | "split" | "replace" => {
                let s = str(0)?;
                let pattern = match &a[1] { V::Function(f) => match &**f { Function::Pattern(p) => Some(p), _ => return wrong(name, 2) }, V::Str(_) if name != "match" => None, _ => return wrong(name, 2) };
                let last = if name == "replace" { 3 } else { 2 };
                let limit = if a.len() <= last || a[last].none() { usize::MAX } else { let n = num(last)?; if n < 0.0 { return problem("D3020", format!("The limit of $${name} must not be negative")) } n as usize };
                match (name, pattern) {
                    ("match", Some(p)) => sequence(matches(p, &s, limit)),
                    ("contains", Some(p)) => V::Bool(p.is_match(&s)),
                    ("contains", _) => V::Bool(s.contains(&*str(1)?)),
                    ("split", Some(p)) => list(p.split(&s).take(limit).map(text).collect()),
                    ("split", _) => { let x = str(1)?; if x.is_empty() { list(s.chars().take(limit).map(|c| text(&c.to_string())).collect()) } else { list(s.split(&*x).take(limit).map(text).collect()) } }
                    (_, None) => { let x = str(1)?; if x.is_empty() { return problem("D3010", "Second argument of replace function cannot be an empty string") } text(&s.replacen(&*x, &str(2)?, limit)) }
                    (_, Some(p)) => {
                        let (mut out, mut at) = (String::new(), 0);
                        for (c, found) in p.captures_iter(&s).zip(matches(p, &s, limit)) {
                            let whole = c.get(0).unwrap();
                            out += &s[at..whole.start()];
                            at = whole.end();
                            if let V::Function(_) = &a[2] {
                                match self.call(&a[2], vec![found], input)? { V::Str(r) => out += &r, _ => return problem("D3012", "Attempted to replace a matched string with a non-string value") }
                                continue;
                            }
                            // $1 is the first group, and $$ a dollar sign.
                            let r = chars(&str(2)?);
                            let mut i = 0;
                            while i < r.len() {
                                if r[i] != '$' { out.push(r[i]); i += 1; continue }
                                if r.get(i + 1) == Some(&'$') { out.push('$'); i += 2; continue }
                                let mut end = i + 1;
                                while r.get(end).is_some_and(char::is_ascii_digit) && (end == i + 1 || r[i + 1..=end].iter().collect::<String>().parse::<usize>().is_ok_and(|n| n < c.len())) { end += 1 }
                                match r[i + 1..end].iter().collect::<String>().parse::<usize>() { Ok(n) => out += c.get(n).map_or("", |g| g.as_str()), Err(_) => out.push('$') }
                                i = end;
                            }
                        }
                        text(&(out + &s[at..]))
                    }
                }
            }
            "join" => {
                let with = if a[1].none() { "".into() } else { str(1)? };
                let all = a[0].items().iter().map(|v| match v { V::Str(s) => Ok(s.to_string()), _ => problem("T0412", "Argument 1 of function \"join\" must be an array of strings") }).collect::<Res<Vec<_>>>()?;
                text(&all.join(&with))
            }

            "number" => match &a[0] {
                V::Num(_) => a[0].clone(),
                V::Bool(b) => V::Num(f64::from(u8::from(*b))),
                V::Str(s) => {
                    let radix = |p: &str, r| s.strip_prefix(p).and_then(|x| u64::from_str_radix(x, r).ok()).map(|n| n as f64);
                    let plain = s.starts_with(|c: char| c.is_ascii_digit() || c == '-') && s.ends_with(|c: char| c.is_ascii_digit());
                    match radix("0x", 16).or(radix("0X", 16)).or(radix("0b", 2)).or(radix("0o", 8)).or(if plain { s.parse().ok() } else { None }).filter(|n: &f64| n.is_finite()) {
                        Some(n) => V::Num(n),
                        None => return problem("D3030", format!("Unable to cast value to a number: \"{s}\"")),
                    }
                }
                _ => return wrong(name, 1),
            },
            "floor" => V::Num(num(0)?.floor()),
            "ceil" => V::Num(num(0)?.ceil()),
            "abs" => V::Num(num(0)?.abs()),
            "round" => V::Num(round(num(0)?, if a[1].none() { 0 } else { num(1)? as i32 })),
            "sqrt" => { let n = num(0)?; if n < 0.0 { return problem("D3060", format!("The sqrt function cannot be applied to a negative number: {n}")) } V::Num(n.sqrt()) }
            "power" => { let n = num(0)?.powf(num(1)?); if !n.is_finite() { return problem("D3061", "The power function has resulted in a value that cannot be represented as a JSON number") } V::Num(n) }
            "random" => {
                let bits = if a[0].none() { uuid::Uuid::new_v4().as_u128() as u64 } else {
                    // The same seed gives the same number (SplitMix64).
                    let mut z = num(0)?.to_bits().wrapping_add(0x9E37_79B9_7F4A_7C15);
                    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                    z ^ (z >> 31)
                };
                V::Num((bits & ((1 << 53) - 1)) as f64 / (1u64 << 53) as f64)
            }
            "formatBase" => {
                let radix = if a[1].none() { 10 } else { num(1)? as u32 };
                if !(2..=36).contains(&radix) { return problem("D3100", format!("The radix of the formatBase function must be between 2 and 36. It was given {radix}")) }
                let n = num(0)?.round_ties_even();
                let (mut rest, mut out) = (n.abs() as u64, vec![]);
                loop { out.push(char::from_digit((rest % u64::from(radix)) as u32, radix).unwrap()); rest /= u64::from(radix); if rest == 0 { break } }
                if n < 0.0 { out.push('-') }
                text(&out.into_iter().rev().collect::<String>())
            }
            "formatNumber" => text(&format_number(num(0)?, &str(1)?)?),
            "formatInteger" => text(&format_integer(num(0)?.floor() as i64, &str(1)?)?),
            "parseInteger" => {
                let (s, picture) = (str(0)?, str(1)?);
                let n = match picture.chars().next() {
                    Some('I' | 'i') => { let up = s.to_uppercase(); (1..4000).find(|n| roman(*n) == up) }
                    Some('A' | 'a') => Some(s.to_uppercase().bytes().fold(0, |n, b| n * 26 + i64::from(b.wrapping_sub(b'A')) + 1)),
                    _ => s.chars().filter(|c| c.is_ascii_digit() || *c == '-').collect::<String>().parse().ok(),
                };
                match n { Some(n) => V::Num(n as f64), None => return problem("D3137", format!("\"{s}\" does not match the picture \"{picture}\"")) }
            }

            "boolean" => if a[0].none() { V::None } else { V::Bool(truthy(&a[0])) },
            "not" => if a[0].none() { V::None } else { V::Bool(!truthy(&a[0])) },
            "exists" => V::Bool(!a[0].none()),
            "type" => if a[0].none() { V::None } else { text(a[0].kind()) },
            "error" => return problem("D3137", if a[0].none() { "$error() function evaluated".into() } else { str(0)?.to_string() }),
            "assert" => match &a[0] { V::Bool(true) => V::None, V::Bool(false) => return problem("D3141", if a[1].none() { "$assert() statement failed".into() } else { str(1)?.to_string() }), _ => return wrong(name, 1) },

            "map" | "filter" | "single" => {
                if a[0].none() { return Ok(V::None) }
                let mut out = vec![];
                for (i, v) in a[0].items().into_iter().enumerate() {
                    if name == "single" && a[1].none() { out.push(v); continue }
                    let r = ask(func(1)?, vec![v.clone(), V::Num(i as f64), a[0].clone()])?;
                    if name == "map" { if !r.none() { out.push(r) } } else if truthy(&r) { out.push(v) }
                }
                if name == "single" {
                    if out.len() > 1 { return problem("D3138", "The $single() function expected exactly 1 matching result. Instead it matched more.") }
                    let Some(v) = out.pop() else { return problem("D3139", "The $single() function expected exactly 1 matching result. Instead it matched 0.") };
                    return Ok(v);
                }
                sequence(out)
            }
            "reduce" => {
                if a[0].none() { return Ok(V::None) }
                let f = func(1)?;
                if let V::Function(x) = f && let Function::Lambda { params, .. } = &**x && params.len() < 2 { return problem("D3050", "The second argument of reduce function must be a function with at least two arguments") }
                let mut items = a[0].items().into_iter().enumerate();
                let mut sum = if a[2].none() { match items.next() { Some((_, v)) => v, None => return Ok(V::None) } } else { a[2].clone() };
                for (i, v) in items { sum = ask(f, vec![sum, v, V::Num(i as f64), a[0].clone()])? }
                sum
            }
            "zip" => {
                let all: Vec<Vec<V>> = a[..given].iter().map(V::items).collect();
                list((0..all.iter().map(Vec::len).min().unwrap_or(0)).map(|i| list(all.iter().map(|l| l[i].clone()).collect())).collect())
            }
            "append" => append(a[0].clone(), a[1].clone()),
            "reverse" => { let mut l = a[0].items(); l.reverse(); list(l) }
            "shuffle" => { let mut l: Vec<_> = a[0].items().into_iter().map(|v| (uuid::Uuid::new_v4(), v)).collect(); l.sort_by_key(|x| x.0); list(l.into_iter().map(|x| x.1).collect()) }
            "distinct" => {
                let V::List(l) = &a[0] else { return Ok(a[0].clone()) };
                let mut out: Vec<V> = vec![];
                for v in &l.items { if !out.iter().any(|o| equal(o, v)) { out.push(v.clone()) } }
                V::List(Rc::new(List { items: out, sequence: l.sequence, ..Default::default() }))
            }
            "sort" => {
                let mut l = a[0].items();
                if a[1].none() {
                    let kind = l.first().map(V::kind);
                    if l.iter().any(|v| Some(v.kind()) != kind || !matches!(v, V::Num(_) | V::Str(_))) { return problem("D3070", "The single argument form of the sort function can only be applied to an array of strings or an array of numbers. Use the second argument to specify a comparison function") }
                    l.sort_by(|a, b| order(a, b).unwrap_or(Ordering::Equal));
                } else {
                    // Insertion by halves: the function says whether its first argument belongs after the second.
                    let mut out: Vec<V> = Vec::with_capacity(l.len());
                    for v in l {
                        let (mut low, mut high) = (0, out.len());
                        while low < high {
                            let mid = (low + high) / 2;
                            if truthy(&self.call(func(1)?, vec![out[mid].clone(), v.clone()], input)?) { high = mid } else { low = mid + 1 }
                        }
                        out.insert(low, v);
                    }
                    l = out;
                }
                list(l)
            }

            "keys" => {
                let mut out: Vec<V> = vec![];
                for v in a[0].items() { if let V::Object(o) = v { for (k, _) in o.iter() { let k = V::Str(k.clone()); if !out.iter().any(|x| equal(x, &k)) { out.push(k) } } } }
                sequence(out)
            }
            "lookup" => look(&a[0], &str(1)?),
            "spread" => match &a[0] {
                V::Object(_) | V::List(_) => sequence(a[0].items().iter().flat_map(|v| match v { V::Object(o) => o.iter().map(|p| V::Object(Rc::new(vec![p.clone()]))).collect(), v => vec![v.clone()] }).collect()),
                v => v.clone(),
            },
            "merge" => {
                if a[0].none() { return Ok(V::None) }
                let mut out: Vec<(Rc<str>, V)> = vec![];
                for v in a[0].items() {
                    let V::Object(o) = v else { return problem("T0412", "Argument 1 of function \"merge\" must be an array of objects") };
                    for (k, v) in o.iter() { match out.iter_mut().find(|x| x.0 == *k) { Some(x) => x.1 = v.clone(), None => out.push((k.clone(), v.clone())) } }
                }
                V::Object(Rc::new(out))
            }
            "sift" | "each" => {
                // `$sift(function)` works on the current value.
                let (from, f) = if a[1].none() { (input.clone(), func(0)?) } else { (a[0].clone(), func(1)?) };
                let V::Object(o) = &from else { return wrong(name, 1) };
                let (mut kept, mut out) = (vec![], vec![]);
                for (k, v) in o.iter() {
                    let r = ask(f, vec![v.clone(), V::Str(k.clone()), from.clone()])?;
                    if truthy(&r) { kept.push((k.clone(), v.clone())) }
                    if !r.none() { out.push(r) }
                }
                if name == "each" { sequence(out) } else if kept.is_empty() { V::None } else { V::Object(Rc::new(kept)) }
            }

            "base64encode" => text(&BASE64_STANDARD.encode(str(0)?.as_bytes())),
            "base64decode" => match BASE64_STANDARD.decode(str(0)?.as_bytes()) { Ok(b) => text(&String::from_utf8_lossy(&b)), Err(e) => return problem("D3137", format!("Not valid Base64: {e}")) },
            "encodeUrlComponent" | "encodeUrl" => {
                const PART: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'!').remove(b'~').remove(b'*').remove(b'\'').remove(b'(').remove(b')');
                const WHOLE: &AsciiSet = &PART.remove(b';').remove(b'/').remove(b'?').remove(b':').remove(b'@').remove(b'&').remove(b'=').remove(b'+').remove(b'$').remove(b',').remove(b'#');
                text(&utf8_percent_encode(&str(0)?, if name == "encodeUrl" { WHOLE } else { PART }).to_string())
            }
            "decodeUrlComponent" | "decodeUrl" => match percent_decode_str(&str(0)?).decode_utf8() { Ok(s) => text(&s), Err(_) => return problem("D3140", format!("Malformed URL passed to ${name}()")) },

            "millis" => V::Num(self.now as f64),
            "now" | "fromMillis" => {
                let at = if name == "now" { 0 } else { 1 };
                let ms = if name == "now" { self.now } else { num(0)? as i64 };
                let (picture, zone) = (a.get(at).cloned().unwrap_or(V::None), a.get(at + 1).cloned().unwrap_or(V::None));
                let minutes = match &zone { V::Str(z) => offset(z).ok_or_else(|| Problem { code: "D3134", message: format!("The timezone {z} is not valid") })?, _ => 0 };
                match &picture { V::Str(p) => text(&format_date(ms, p, minutes)?), _ if minutes == 0 => text(&crate::util::iso(ms)), _ => text(&format_date(ms, "[Y0001]-[M01]-[D01]T[H01]:[m01]:[s01].[f001][Z01:01t]", minutes)?) }
            }
            "toMillis" => {
                let s = str(0)?;
                let ms = if a[1].none() { read_iso(&s).ok_or_else(|| Problem { code: "D3110", message: format!("The argument of the toMillis function must be an ISO 8601 formatted timestamp. Given \"{s}\"") })? } else { match read_date(&s, &str(1)?)? { Some(ms) => ms, None => return Ok(V::None) } };
                V::Num(ms as f64)
            }

            "partition" => {
                if a[0].none() { return Ok(V::None) }
                let n = num(1)?.floor();
                if n < 1.0 { return problem("D3137", "The chunk size of $partition must be a positive number") }
                list(a[0].items().chunks(n as usize).map(|c| list(c.to_vec())).collect())
            }
            "range" => {
                let (from, to, by) = (num(0)?, num(1)?, num(2)?);
                if by == 0.0 { return problem("D3137", "The step of $range must not be 0") }
                let count = ((to - from) / by).floor();
                if count >= 1000.0 * 1000.0 { return problem("D2014", "$range would make too many numbers") }
                list((0..=(count.max(-1.0) as i64)).map(|i| V::Num(from + i as f64 * by)).collect())
            }
            "hash" => match crate::sfn::intrinsic::hash(&string(&a[0]), &str(1)?) { Some(h) => text(&h), None => return problem("D3137", "The algorithm of $hash must be MD5, SHA-1, SHA-256, SHA-384 or SHA-512") },
            "uuid" => text(&uuid::Uuid::new_v4().to_string()),
            "parse" => match serde_json::from_str::<Value>(&str(0)?) { Ok(v) => V::from(&v), Err(e) => return problem("D3137", format!("$parse was given text that is not JSON: {e}")) },
            _ => return problem("T1006", format!("${name} is not supported")),
        })
    }
}

/// XPath number pictures such as `#,##0.00`, `01%` and `0.0;(0.0)`.
fn format_number(n: f64, picture: &str) -> Res<String> {
    let (positive, negative) = picture.split_once(';').map_or((picture, None), |(a, b)| (a, Some(b)));
    let p = if n < 0.0 { negative.unwrap_or(positive) } else { positive };
    let digit = |c: char| "0123456789#,.".contains(c);
    let Some(from) = p.find(digit) else { return problem("D3085", "The picture string of formatNumber must have a digit") };
    let to = p.rfind(digit).unwrap() + 1;
    let (before, mask, after) = (&p[..from], &p[from..to], &p[to..]);
    if mask.matches('.').count() > 1 { return problem("D3081", "The picture string must not contain more than one decimal separator") }
    let scale = if before.contains('%') || after.contains('%') { 100.0 } else if before.contains('‰') || after.contains('‰') { 1000.0 } else { 1.0 };
    let (whole, part) = mask.split_once('.').unwrap_or((mask, ""));
    let count = |s: &str, all: bool| s.chars().filter(|c| c.is_ascii_digit() || (all && *c == '#')).count();
    let value = round(n.abs() * scale, count(part, true) as i32);
    let s = format!("{value:.*}", count(part, true));
    let (mut a, mut b) = s.split_once('.').map_or((s.clone(), String::new()), |(a, b)| (a.into(), b.to_string()));
    while b.len() > count(part, false) && b.ends_with('0') { b.pop(); }
    if a == "0" && count(whole, false) == 0 { a.clear() }
    while a.len() < count(whole, false) { a.insert(0, '0') }
    if let Some(size) = whole.rfind(',').map(|i| whole.len() - i - 1).filter(|s| *s > 0) { a = grouped(&a, size) }
    let sign = if n < 0.0 && negative.is_none() { "-" } else { "" };
    Ok(format!("{sign}{before}{a}{}{b}{after}", if b.is_empty() { "" } else { "." }))
}
fn grouped(s: &str, size: usize) -> String {
    s.chars().enumerate().flat_map(|(i, c)| [(i > 0 && (s.len() - i) % size == 0).then_some(','), Some(c)]).flatten().collect()
}
fn roman(mut n: i64) -> String {
    let mut out = String::new();
    for (v, s) in [(1000, "M"), (900, "CM"), (500, "D"), (400, "CD"), (100, "C"), (90, "XC"), (50, "L"), (40, "XL"), (10, "X"), (9, "IX"), (5, "V"), (4, "IV"), (1, "I")] { while n >= v { out += s; n -= v } }
    out
}
fn ordinal(n: i64) -> &'static str {
    match (n % 100, n % 10) { (11..=13, _) => "th", (_, 1) => "st", (_, 2) => "nd", (_, 3) => "rd", _ => "th" }
}
fn format_integer(n: i64, picture: &str) -> Res<String> {
    let (main, ord) = picture.strip_suffix(";o").map_or((picture, false), |p| (p, true));
    let size = n.unsigned_abs() as i64;
    let mut s = match main {
        "I" => roman(size),
        "i" => roman(size).to_lowercase(),
        "A" | "a" => {
            let (mut n, mut s) = (size, String::new());
            while n > 0 { s.insert(0, (b'A' + ((n - 1) % 26) as u8) as char); n = (n - 1) / 26 }
            if main == "a" { s.to_lowercase() } else { s }
        }
        "w" | "W" | "Ww" => return problem("D3130", "Numbers written as words are not supported by this emulator yet"),
        m => {
            let width = m.chars().filter(char::is_ascii_digit).count();
            if width == 0 { return problem("D3130", format!("Formatting or parsing an integer with the picture {picture} is not supported")) }
            let s = format!("{size:0width$}");
            match m.rfind(',') { Some(i) => grouped(&s, m.len() - i - 1), None => s }
        }
    };
    if ord { s += ordinal(size) }
    Ok(if n < 0 { format!("-{s}") } else { s })
}

const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
const DAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

/// Minutes in an offset such as `+0100` or `-05:30`.
fn offset(z: &str) -> Option<i64> {
    let digits: String = z.chars().filter(char::is_ascii_digit).collect();
    let n: i64 = digits.parse().ok()?;
    let m = if digits.len() <= 2 { n * 60 } else { n / 100 * 60 + n % 100 };
    Some(if z.starts_with('-') { -m } else { m })
}

/// Splits a picture into plain text and `[...]` parts: the letter, how to show it, and the widest it may be.
fn parts(picture: &str) -> Res<Vec<(Option<char>, String, Option<usize>)>> {
    let (mut out, mut rest) = (vec![], picture);
    while let Some(i) = rest.find('[') {
        if i > 0 { out.push((None, rest[..i].replace("]]", "]"), None)) }
        if let Some(r) = rest[i..].strip_prefix("[[") { out.push((None, "[".into(), None)); rest = r; continue }
        let Some(end) = rest[i..].find(']') else { return problem("D3135", "No matching closing bracket \"]\" in date/time picture string") };
        let inner: String = rest[i + 1..i + end].chars().filter(|c| !c.is_whitespace()).collect();
        let (body, width) = inner.split_once(',').map_or((inner.as_str(), None), |(b, w)| (b, w.rsplit('-').next().and_then(|w| w.parse().ok())));
        let Some(letter) = body.chars().next() else { return problem("D3132", "Empty component in date/time picture string") };
        out.push((Some(letter), body[letter.len_utf8()..].to_string(), width));
        rest = &rest[i + end + 1..];
    }
    if !rest.is_empty() { out.push((None, rest.replace("]]", "]"), None)) }
    Ok(out)
}

fn format_date(ms: i64, picture: &str, minutes: i64) -> Res<String> {
    let Ok(t) = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms + minutes * 60_000) * 1_000_000) else { return problem("D3137", "The time is out of range") };
    let mut out = String::new();
    for (letter, how, width) in parts(picture)? {
        let Some(letter) = letter else { out += &how; continue };
        let (n, default) = match letter {
            'Y' => (i64::from(t.year()), "1"),
            'M' => (i64::from(u8::from(t.month())), "1"),
            'D' => (i64::from(t.day()), "1"),
            'd' => (i64::from(t.ordinal()), "1"),
            'F' => (i64::from(t.weekday().number_from_monday()), "n"),
            'W' => (i64::from(t.iso_week()), "1"),
            'H' => (i64::from(t.hour()), "1"),
            'h' => (i64::from((t.hour() + 11) % 12 + 1), "1"),
            'P' => (i64::from(t.hour() >= 12), "n"),
            'm' => (i64::from(t.minute()), "01"),
            's' => (i64::from(t.second()), "01"),
            'f' => (i64::from(t.millisecond()), "1"),
            'Z' | 'z' => {
                let (sign, m) = (if minutes < 0 { '-' } else { '+' }, minutes.abs());
                if minutes == 0 && how.ends_with('t') { out.push('Z'); continue }
                if letter == 'z' { out += "GMT" }
                let how = how.trim_end_matches('t');
                out += &match how { "0" | "1" | "01" => format!("{sign}{:02}", m / 60), "0000" | "0001" | "0101" => format!("{sign}{:02}{:02}", m / 60, m % 60), _ => format!("{sign}{:02}:{:02}", m / 60, m % 60) };
                continue;
            }
            'C' | 'E' => { out += "ISO"; continue }
            c => return problem("D3132", format!("Unknown component specifier {c} in date/time picture string")),
        };
        let how = if how.is_empty() { default } else { how.trim_start_matches('#') };
        if how.starts_with(['n', 'N']) {
            let name = match letter { 'M' => MONTHS[n as usize - 1], 'F' => DAYS[n as usize - 1], 'P' => ["am", "pm"][n as usize], c => return problem("D3133", format!("The 'name' modifier can only be applied to months and days in the date/time picture string, not {c}")) };
            let name = match how { "Nn" => name.to_string(), h if h.starts_with('N') => name.to_uppercase(), _ => name.to_lowercase() };
            out.extend(name.chars().take(width.unwrap_or(99)));
            continue;
        }
        if letter == 'f' {
            let size = how.len().max(1);
            out += &format!("{n:03}000000")[..if size > 1 { size.min(9) } else { 1 }.max(if how == "001" { 3 } else { 1 })];
            continue;
        }
        let (main, ord) = how.strip_suffix('o').map_or((how, ""), |h| (h, ";o"));
        // [Y01] and [Y,2-2] show only the last two digits of the year.
        let two = letter == 'Y' && (main.len() == 2 || width == Some(2));
        out += &format_integer(if two { n % 100 } else { n }, &format!("{}{ord}", if two { "01" } else { main }))?;
    }
    Ok(out)
}

fn stamp(y: i32, mo: i64, d: i64, day_ms: i64) -> Option<i64> {
    let date = time::Date::from_calendar_date(y, time::Month::try_from(u8::try_from(mo).ok()?).ok()?, u8::try_from(d).ok()?).ok()?;
    Some(date.midnight().assume_utc().unix_timestamp() * 1000 + day_ms)
}

/// ISO 8601 in its usual forms, from a year alone to a time with an offset.
pub fn read_iso(s: &str) -> Option<i64> {
    let p = regex_lite::Regex::new(r"^(\d{4})(?:-(\d{2})(?:-(\d{2}))?)?(?:T(\d{2}):(\d{2})(?::(\d{2})(?:[.,](\d+))?)?)?(Z|[+-]\d{2}:?\d{2})?$").unwrap();
    let c = p.captures(s)?;
    let n = |i: usize, d: i64| c.get(i).map_or(Some(d), |m| m.as_str().parse().ok());
    let ms = c.get(7).map_or(0, |f| format!("{:0<3}", f.as_str())[..3].parse().unwrap_or(0));
    let zone = c.get(8).map_or(0, |z| if z.as_str() == "Z" { 0 } else { offset(z.as_str()).unwrap_or(0) });
    let (h, m, sec) = (n(4, 0)?, n(5, 0)?, n(6, 0)?);
    if h > 24 || m > 59 || sec > 59 { return None }
    stamp(n(1, 0)? as i32, n(2, 1)?, n(3, 1)?, ((h * 60 + m - zone) * 60 + sec) * 1000 + ms)
}

fn read_date(s: &str, picture: &str) -> Res<Option<i64>> {
    let (mut p, mut letters) = ("(?i)^".to_string(), vec![]);
    for (letter, how, width) in parts(picture)? {
        let Some(letter) = letter else { p += &regex_lite::escape(&how); continue };
        letters.push(letter);
        let digits = how.trim_end_matches('o').chars().filter(char::is_ascii_digit).count();
        p += &if how.starts_with(['n', 'N']) || (letter == 'P') { "([a-z]+)".into() } else if letter == 'Z' || letter == 'z' { "(?:GMT)?(Z|[+-]\\d{1,2}:?(?:\\d{2})?)".to_string() } else if digits > 1 { format!("(\\d{{{}}})", width.unwrap_or(digits)) } else { "(\\d+)".into() };
        if how.ends_with('o') { p += "(?:st|nd|rd|th)" }
    }
    let Some(c) = regex_lite::Regex::new(&format!("{p}$")).ok().and_then(|r| r.captures(s).map(|c| c.iter().skip(1).map(|m| m.map_or("", |m| m.as_str()).to_string()).collect::<Vec<_>>())) else { return Ok(None) };
    let (mut y, mut mo, mut d, mut h, mut m, mut sec, mut ms, mut zone, mut pm) = (OffsetDateTime::now_utc().year(), 1, 1, 0, 0, 0, 0, 0, None);
    for (letter, v) in letters.iter().zip(&c) {
        let n: i64 = v.parse().unwrap_or(0);
        let name = |all: &[&str]| all.iter().position(|x| v.len() >= 3 && x.to_lowercase().starts_with(&v.to_lowercase())).map(|i| i as i64 + 1);
        match letter {
            'Y' => y = if v.len() == 2 { 2000 + n as i32 } else { n as i32 },
            'M' => mo = if n > 0 { n } else { name(&MONTHS).unwrap_or(0) },
            'D' => d = n,
            'H' | 'h' => h = n,
            'm' => m = n,
            's' => sec = n,
            'f' => ms = format!("{v:0<3}")[..3].parse().unwrap_or(0),
            'P' => pm = Some(v.eq_ignore_ascii_case("pm")),
            'Z' | 'z' => zone = if v.eq_ignore_ascii_case("z") { 0 } else { offset(v).unwrap_or(0) },
            'F' => {}
            c => return problem("D3136", format!("The date/time picture string has the component {c}, which cannot be read back")),
        }
    }
    if let Some(pm) = pm { h = h % 12 + if pm { 12 } else { 0 } }
    Ok(stamp(y, mo, d, ((h * 60 + m - zone) * 60 + sec) * 1000 + ms))
}
