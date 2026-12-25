//! CloudWatch Logs: groups, streams, reading and filtering.
use crate::{Scope, awsjson, error::{AwsError, Result}, kv::Kv, util::now_ms};
use axum::{body::Body, http::{Request, Response}};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{path::Path, sync::{Arc, Mutex, MutexGuard}};

const GROUP: &str = "logs-group";
const STREAM: &str = "logs-stream";
const DAY: i64 = 86_400_000;

pub struct Logs {
    kv: Arc<Kv>,
    db: Mutex<Connection>,
}

fn error(code: &'static str, m: impl Into<String>) -> AwsError {
    AwsError::new(400, code, m)
}
fn bad(m: impl Into<String>) -> AwsError {
    error("InvalidParameterException", m)
}
fn need<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().filter(|s| !s.is_empty()).ok_or_else(|| bad(format!("{k} must be given")))
}

impl Logs {
    pub fn open(data_dir: &Path, kv: Arc<Kv>) -> Result<Arc<Logs>> {
        let db = Connection::open(data_dir.join("logs.db"))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
            CREATE TABLE IF NOT EXISTS lines(id INTEGER PRIMARY KEY AUTOINCREMENT, grp TEXT NOT NULL, stream TEXT NOT NULL, at INTEGER NOT NULL, stored INTEGER NOT NULL, text TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS by_stream ON lines(grp, stream, at, id);
            CREATE INDEX IF NOT EXISTS by_group ON lines(grp, at, id);")?;
        Ok(Arc::new(Logs { kv, db: Mutex::new(db) }))
    }
    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub async fn handle(&self, req: Request<Body>, scope: &Scope) -> Response<Body> {
        let r = match awsjson::read(req, 8 << 20).await {
            Ok((op, input)) => self.call(&op, &input, scope),
            Err(e) => Err(e),
        };
        r.map_or_else(|e| e.json_response(), |v| awsjson::reply(&v))
    }

    /// Forgets lines past each group's retention time.
    pub async fn watch(self: Arc<Self>) {
        loop {
            for g in self.kv.list(GROUP).unwrap_or_default() {
                if let Some(days) = g["retention"].as_i64() {
                    let _ = self.db().execute("DELETE FROM lines WHERE grp=? AND at<?", params![g["arn"].as_str(), now_ms() - days * DAY]);
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(600)).await;
        }
    }

    pub fn arn(region: &str, account: &str, name: &str) -> String {
        format!("arn:aws:logs:{region}:{account}:log-group:{name}")
    }
    /// The group a request names, by name or ARN.
    fn group(&self, input: &Value, scope: &Scope) -> Result<Value> {
        let id = input["logGroupName"].as_str().or(input["logGroupIdentifier"].as_str()).ok_or_else(|| bad("logGroupName must be given"))?;
        let arn = if id.starts_with("arn:") { id.trim_end_matches(":*").to_string() } else { Self::arn(&scope.region, scope.account(), id) };
        self.kv.get(GROUP, &arn)?.ok_or_else(|| error("ResourceNotFoundException", "The specified log group does not exist."))
    }
    fn stream(&self, group: &str, name: &str) -> Result<Value> {
        self.kv.get(STREAM, &format!("{group} {name}"))?.ok_or_else(|| error("ResourceNotFoundException", "The specified log stream does not exist."))
    }
    fn create_group(&self, arn: &str, input: &Value) -> Result<()> {
        let name = arn.split_once(":log-group:").map_or("", |a| a.1);
        self.kv.put(GROUP, arn, &json!({"arn": arn, "name": name, "created": now_ms(), "retention": null, "kms": input["kmsKeyId"], "class": input["logGroupClass"].as_str().unwrap_or("STANDARD"), "tags": input["tags"].as_object().cloned().unwrap_or_default()}))
    }
    fn create_stream(&self, group: &str, name: &str) -> Result<()> {
        self.kv.put(STREAM, &format!("{group} {name}"), &json!({"group": group, "name": name, "created": now_ms(), "first": null, "last": null, "stored": null}))
    }

    pub fn has(&self, region: &str, account: &str, group: &str) -> bool {
        self.kv.get(GROUP, &Self::arn(region, account, group)).is_ok_and(|g| g.is_some())
    }

    /// Writes lines for a service here, creating the group and stream if needed.
    pub fn write(&self, region: &str, account: &str, group: &str, stream: &str, lines: &[(i64, String)]) {
        let arn = Self::arn(region, account, group);
        let go = || -> Result<()> {
            if self.kv.get(GROUP, &arn)?.is_none() {
                self.create_group(&arn, &json!({}))?;
            }
            if self.kv.get(STREAM, &format!("{arn} {stream}"))?.is_none() {
                self.create_stream(&arn, stream)?;
            }
            self.add(&arn, stream, lines)
        };
        if let Err(e) = go() {
            println!("could not save logs: {}", e.message);
        }
    }

    fn add(&self, group: &str, stream: &str, lines: &[(i64, String)]) -> Result<()> {
        let now = now_ms();
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            for (at, text) in lines {
                tx.execute("INSERT INTO lines(grp,stream,at,stored,text) VALUES(?,?,?,?,?)", params![group, stream, at, now, text])?;
            }
            tx.commit()?;
        }
        let mut s = self.stream(group, stream)?;
        let first = lines.iter().map(|l| l.0).min().unwrap_or(now);
        s["first"] = json!(s["first"].as_i64().map_or(first, |f| f.min(first)));
        s["last"] = json!(s["last"].as_i64().unwrap_or(0).max(lines.iter().map(|l| l.0).max().unwrap_or(0)));
        s["stored"] = json!(now);
        self.kv.put(STREAM, &format!("{group} {stream}"), &s)
    }

    fn bytes(&self, group: &str) -> i64 {
        // AWS counts 26 extra bytes for each line.
        self.db().query_row("SELECT COALESCE(SUM(LENGTH(text)+26),0) FROM lines WHERE grp=?", [group], |r| r.get(0)).unwrap_or(0)
    }

    fn call(&self, op: &str, input: &Value, scope: &Scope) -> Result<Value> {
        let here = Self::arn(&scope.region, scope.account(), "");
        match op {
            "CreateLogGroup" => {
                let name = need(input, "logGroupName")?;
                if name.len() > 512 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-/.#".contains(&b)) {
                    return Err(bad("1 validation error detected: Value at 'logGroupName' failed to satisfy constraint: Member must satisfy regular expression pattern: [\\.\\-_/#A-Za-z0-9]+"));
                }
                let arn = Self::arn(&scope.region, scope.account(), name);
                if self.kv.get(GROUP, &arn)?.is_some() {
                    return Err(error("ResourceAlreadyExistsException", "The specified log group already exists"));
                }
                self.create_group(&arn, input)?;
                Ok(json!({}))
            }
            "DeleteLogGroup" => {
                let g = self.group(input, scope)?;
                let arn = g["arn"].as_str().unwrap_or("");
                for s in self.streams(arn)? {
                    self.kv.delete(STREAM, &format!("{arn} {}", s["name"].as_str().unwrap_or("")))?;
                }
                self.db().execute("DELETE FROM lines WHERE grp=?", [arn])?;
                self.kv.delete(GROUP, arn)?;
                Ok(json!({}))
            }
            "DescribeLogGroups" => {
                let (prefix, part) = (input["logGroupNamePrefix"].as_str().unwrap_or(""), input["logGroupNamePattern"].as_str().unwrap_or(""));
                let all: Vec<_> = self.kv.list(GROUP)?.into_iter().filter(|g| {
                    let name = g["name"].as_str().unwrap_or("");
                    g["arn"].as_str().is_some_and(|a| a.starts_with(&here)) && name.starts_with(prefix) && name.to_lowercase().contains(&part.to_lowercase())
                }).collect();
                let mut out = page("logGroups", all, input)?;
                for g in out["logGroups"].as_array_mut().unwrap() {
                    let arn = g["arn"].as_str().unwrap_or("").to_string();
                    let mut x = json!({"logGroupName": g["name"], "creationTime": g["created"], "metricFilterCount": 0, "arn": format!("{arn}:*"), "logGroupArn": arn, "storedBytes": self.bytes(&arn), "logGroupClass": g["class"]});
                    for (to, from) in [("retentionInDays", "retention"), ("kmsKeyId", "kms")] {
                        if !g[from].is_null() {
                            x[to] = g[from].clone();
                        }
                    }
                    *g = x;
                }
                Ok(out)
            }
            "PutRetentionPolicy" | "DeleteRetentionPolicy" => {
                let mut g = self.group(input, scope)?;
                g["retention"] = if op.starts_with('P') {
                    let days = input["retentionInDays"].as_i64().unwrap_or(0);
                    if ![1, 3, 5, 7, 14, 30, 60, 90, 120, 150, 180, 365, 400, 545, 731, 1096, 1827, 2192, 2557, 2922, 3288, 3653].contains(&days) {
                        return Err(bad(format!("{days} is not one of the retention periods CloudWatch Logs offers")));
                    }
                    json!(days)
                } else { Value::Null };
                self.kv.put(GROUP, g["arn"].as_str().unwrap_or(""), &g)?;
                Ok(json!({}))
            }
            "TagLogGroup" | "UntagLogGroup" | "ListTagsLogGroup" | "TagResource" | "UntagResource" | "ListTagsForResource" => {
                let mut named = input.clone();
                if !input["resourceArn"].is_null() {
                    named["logGroupName"] = input["resourceArn"].clone();
                }
                let mut g = self.group(&named, scope)?;
                if op.starts_with("List") {
                    return Ok(json!({"tags": g["tags"]}));
                }
                let tags = g["tags"].as_object_mut().unwrap();
                if op.starts_with('T') {
                    tags.extend(input["tags"].as_object().cloned().unwrap_or_default());
                } else {
                    let gone = input["tagKeys"].as_array().or(input["tags"].as_array()).cloned().unwrap_or_default();
                    tags.retain(|k, _| !gone.iter().any(|g| g == k));
                }
                self.kv.put(GROUP, g["arn"].as_str().unwrap_or(""), &g)?;
                Ok(json!({}))
            }
            "CreateLogStream" => {
                let g = self.group(input, scope)?;
                let (arn, name) = (g["arn"].as_str().unwrap_or(""), need(input, "logStreamName")?);
                if name.contains([':', '*']) || name.len() > 512 {
                    return Err(bad("logStreamName must not contain : or * and can have at most 512 characters"));
                }
                if self.kv.get(STREAM, &format!("{arn} {name}"))?.is_some() {
                    return Err(error("ResourceAlreadyExistsException", "The specified log stream already exists"));
                }
                self.create_stream(arn, name)?;
                Ok(json!({}))
            }
            "DeleteLogStream" => {
                let g = self.group(input, scope)?;
                let (arn, name) = (g["arn"].as_str().unwrap_or(""), need(input, "logStreamName")?);
                self.stream(arn, name)?;
                self.kv.delete(STREAM, &format!("{arn} {name}"))?;
                self.db().execute("DELETE FROM lines WHERE grp=? AND stream=?", [arn, name])?;
                Ok(json!({}))
            }
            "DescribeLogStreams" => {
                let g = self.group(input, scope)?;
                let arn = g["arn"].as_str().unwrap_or("");
                let prefix = input["logStreamNamePrefix"].as_str().unwrap_or("");
                let mut all = self.streams(arn)?;
                all.retain(|s| s["name"].as_str().is_some_and(|n| n.starts_with(prefix)));
                if input["orderBy"] == "LastEventTime" {
                    if !prefix.is_empty() {
                        return Err(bad("Cannot order by LastEventTime with a logStreamNamePrefix."));
                    }
                    all.sort_by_key(|s| s["last"].as_i64().unwrap_or(0));
                }
                if input["descending"] == true {
                    all.reverse();
                }
                let shown = all.iter().map(|s| {
                    let mut x = json!({"logStreamName": s["name"], "creationTime": s["created"], "arn": format!("{arn}:log-stream:{}", s["name"].as_str().unwrap_or("")), "storedBytes": 0, "uploadSequenceToken": "1"});
                    for (to, from) in [("firstEventTimestamp", "first"), ("lastEventTimestamp", "last"), ("lastIngestionTime", "stored")] {
                        if !s[from].is_null() {
                            x[to] = s[from].clone();
                        }
                    }
                    x
                }).collect();
                page("logStreams", shown, input)
            }
            "PutLogEvents" => {
                let g = self.group(input, scope)?;
                let (arn, name) = (g["arn"].as_str().unwrap_or(""), need(input, "logStreamName")?);
                self.stream(arn, name)?;
                let events = input["logEvents"].as_array().filter(|e| (1..=10_000).contains(&e.len())).ok_or_else(|| bad("logEvents must have between 1 and 10000 entries"))?;
                let mut lines = vec![];
                for e in events {
                    lines.push((e["timestamp"].as_i64().ok_or_else(|| bad("Every log event needs a timestamp"))?, need(e, "message")?.to_string()));
                }
                if lines.windows(2).any(|w| w[0].0 > w[1].0) {
                    return Err(bad("Log events in a single PutLogEvents request must be in chronological order."));
                }
                // Lines too far from the present are dropped, and the answer says which.
                let now = now_ms();
                let old = lines.iter().take_while(|l| l.0 < now - 14 * DAY).count();
                let new = lines.iter().position(|l| l.0 > now + 2 * 3_600_000).unwrap_or(lines.len());
                let mut out = json!({"nextSequenceToken": "1"});
                if old > 0 {
                    out["rejectedLogEventsInfo"]["tooOldLogEventEndIndex"] = json!(old);
                }
                if new < lines.len() {
                    out["rejectedLogEventsInfo"]["tooNewLogEventStartIndex"] = json!(new);
                }
                if old < new {
                    self.add(arn, name, &lines[old..new])?;
                }
                Ok(out)
            }
            "GetLogEvents" => {
                let g = self.group(input, scope)?;
                let (arn, name) = (g["arn"].as_str().unwrap_or(""), need(input, "logStreamName")?);
                self.stream(arn, name)?;
                let limit = input["limit"].as_i64().unwrap_or(10_000).clamp(1, 10_000);
                let (from, until) = (input["startTime"].as_i64().unwrap_or(0), input["endTime"].as_i64().unwrap_or(i64::MAX));
                // A token marks a place in the stream, and the direction to read from there.
                let token = input["nextToken"].as_str().map(|t| t.split_once('/').and_then(|(d, at)| {
                    let (at, id) = at.split_once('.')?;
                    Some((d.to_string(), at.parse::<i64>().ok()?, id.parse::<i64>().ok()?))
                }).ok_or_else(|| bad("The specified nextToken is invalid."))).transpose()?;
                let forward = token.as_ref().map_or(input["startFromHead"] == true, |t| t.0 == "f");
                let (at, id) = token.as_ref().map_or(if forward { (i64::MIN, 0) } else { (i64::MAX, 0) }, |t| (t.1, t.2));
                let db = self.db();
                let sql = format!("SELECT id,at,stored,text FROM lines WHERE grp=? AND stream=? AND at>=? AND at<? AND (at,id){}(?,?) ORDER BY at {d},id {d} LIMIT ?", if forward { ">" } else { "<" }, d = if forward { "ASC" } else { "DESC" });
                let mut q = db.prepare_cached(&sql)?;
                let mut rows = q.query_map(params![arn, name, from, until, at, id, limit], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
                if !forward {
                    rows.reverse();
                }
                let mark = |d: &str, r: Option<&(i64, i64, i64, String)>| match r {
                    Some(r) => format!("{d}/{}.{}", r.1, r.0),
                    // At the end, the same token comes back.
                    None => token.as_ref().filter(|t| t.0 == d).map_or(format!("{d}/{}.{}", if d == "f" { from.max(1) - 1 } else { i64::MAX }, 0), |t| format!("{d}/{}.{}", t.1, t.2)),
                };
                Ok(json!({"events": rows.iter().map(|r| json!({"timestamp": r.1, "message": r.3, "ingestionTime": r.2})).collect::<Vec<_>>(), "nextForwardToken": mark("f", rows.last()), "nextBackwardToken": mark("b", rows.first())}))
            }
            "FilterLogEvents" => {
                let g = self.group(input, scope)?;
                let arn = g["arn"].as_str().unwrap_or("");
                let filter = Filter::parse(input["filterPattern"].as_str().unwrap_or(""))?;
                let names = input["logStreamNames"].as_array();
                let prefix = input["logStreamNamePrefix"].as_str().unwrap_or("");
                let limit = input["limit"].as_u64().unwrap_or(10_000).clamp(1, 10_000) as usize;
                let (mut at, mut id) = (input["startTime"].as_i64().unwrap_or(0), 0);
                if let Some(t) = input["nextToken"].as_str() {
                    (at, id) = t.split_once('.').and_then(|(a, i)| Some((a.parse().ok()?, i.parse().ok()?))).ok_or_else(|| bad("The specified nextToken is invalid."))?;
                }
                let db = self.db();
                let mut q = db.prepare_cached("SELECT id,at,stored,text,stream FROM lines WHERE grp=? AND at<? AND (at,id)>(?,?) ORDER BY at,id")?;
                let mut rows = q.query(params![arn, input["endTime"].as_i64().map_or(i64::MAX, |e| e.saturating_add(1)), at, id])?;
                let (mut found, mut next) = (vec![], None);
                while let Some(r) = rows.next()? {
                    let (id, at, text, stream): (i64, i64, String, String) = (r.get(0)?, r.get(1)?, r.get(3)?, r.get(4)?);
                    if !stream.starts_with(prefix) || names.is_some_and(|n| !n.iter().any(|x| *x == stream)) || !filter.matches(&text) {
                        continue;
                    }
                    found.push(json!({"logStreamName": stream, "timestamp": at, "message": text, "ingestionTime": r.get::<_, i64>(2)?, "eventId": format!("{at:020}{id:036}")}));
                    if found.len() == limit {
                        next = Some(format!("{at}.{id}"));
                        break;
                    }
                }
                let mut out = json!({"events": found, "searchedLogStreams": []});
                if let Some(n) = next {
                    out["nextToken"] = json!(n);
                }
                Ok(out)
            }
            "DescribeSubscriptionFilters" => self.group(input, scope).map(|_| json!({"subscriptionFilters": []})),
            "DescribeMetricFilters" => Ok(json!({"metricFilters": []})),
            _ => Err(AwsError::not_implemented(format!("logs:{op}"))),
        }
    }

    fn streams(&self, group: &str) -> Result<Vec<Value>> {
        Ok(self.kv.list(STREAM)?.into_iter().filter(|s| s["group"] == group).collect())
    }
}

/// A filter pattern: words that must all appear, or a condition on JSON fields.
enum Filter {
    Words { all: Vec<String>, any: Vec<String>, none: Vec<String> },
    Json(Test),
}
enum Test {
    And(Box<Test>, Box<Test>),
    Or(Box<Test>, Box<Test>),
    Is(Vec<String>, String, String),
}

impl Filter {
    fn parse(text: &str) -> Result<Filter> {
        let text = text.trim();
        let wrong = || bad("Invalid filter pattern");
        if let Some(inner) = text.strip_prefix('{') {
            let tokens = tokens(inner.strip_suffix('}').ok_or_else(wrong)?);
            let mut at = 0;
            let t = test(&tokens, &mut at, 0).filter(|_| at == tokens.len()).ok_or_else(wrong)?;
            return Ok(Filter::Json(t));
        }
        if text.starts_with('[') || text.starts_with('%') {
            return Err(AwsError::not_implemented("This kind of log filter pattern"));
        }
        let (mut all, mut any, mut none) = (vec![], vec![], vec![]);
        for t in tokens(text) {
            let (list, t) = match t.chars().next() {
                Some('?') => (&mut any, &t[1..]),
                Some('-') => (&mut none, &t[1..]),
                _ => (&mut all, t.as_str()),
            };
            list.push(t.trim_matches('"').to_string());
        }
        Ok(Filter::Words { all, any, none })
    }
    fn matches(&self, line: &str) -> bool {
        match self {
            Filter::Words { all, any, none } => all.iter().all(|w| line.contains(w)) && (any.is_empty() || any.iter().any(|w| line.contains(w))) && !none.iter().any(|w| line.contains(w)),
            Filter::Json(t) => serde_json::from_str(line).is_ok_and(|v| holds(t, &v)),
        }
    }
}

fn tokens(s: &str) -> Vec<String> {
    let (mut out, mut now, mut quoted) = (vec![], String::new(), false);
    for c in s.chars() {
        let op = |c: char| "=!<>".contains(c);
        if c == '"' {
            quoted = !quoted;
        } else if !quoted {
            if c.is_whitespace() || c == '(' || c == ')' {
                if !now.is_empty() {
                    out.push(std::mem::take(&mut now));
                }
                if !c.is_whitespace() {
                    out.push(c.into());
                }
                continue;
            }
            // Comparison signs may be written without spaces around them.
            if now.starts_with('$') && op(c) || !now.is_empty() && now.chars().all(op) && !op(c) {
                out.push(std::mem::take(&mut now));
            }
        } else if !now.is_empty() && now.chars().all(op) {
            out.push(std::mem::take(&mut now));
        }
        now.push(c);
    }
    if !now.is_empty() {
        out.push(now);
    }
    out
}

fn test(t: &[String], at: &mut usize, depth: usize) -> Option<Test> {
    if depth > 50 {
        return None;
    }
    let one = |at: &mut usize| -> Option<Test> {
        if t.get(*at)? == "(" {
            *at += 1;
            let inner = test(t, at, depth + 1)?;
            *at += 1;
            return (t.get(*at - 1)? == ")").then_some(inner);
        }
        let path = t.get(*at)?.strip_prefix("$.")?.replace('[', ".").replace(']', "").split('.').map(String::from).collect();
        let (op, value) = (t.get(*at + 1)?.clone(), t.get(*at + 2)?.clone());
        *at += 3;
        (matches!(op.as_str(), "=" | "!=" | "<" | ">" | "<=" | ">=") || op == "IS" || op == "NOT").then_some(Test::Is(path, op, value))
    };
    let and = |at: &mut usize| -> Option<Test> {
        let mut left = one(at)?;
        while t.get(*at).is_some_and(|x| x == "&&") {
            *at += 1;
            left = Test::And(Box::new(left), Box::new(one(at)?));
        }
        Some(left)
    };
    let mut left = and(at)?;
    while t.get(*at).is_some_and(|x| x == "||") {
        *at += 1;
        left = Test::Or(Box::new(left), Box::new(and(at)?));
    }
    Some(left)
}

fn holds(t: &Test, v: &Value) -> bool {
    match t {
        Test::And(a, b) => holds(a, v) && holds(b, v),
        Test::Or(a, b) => holds(a, v) || holds(b, v),
        Test::Is(path, op, want) => {
            let found = path.iter().try_fold(v, |v, p| p.parse::<usize>().ok().and_then(|i| v.get(i)).or_else(|| v.get(p.as_str())));
            match op.as_str() {
                "IS" => return match want.as_str() { "NULL" => found.is_some_and(Value::is_null), "TRUE" => found == Some(&json!(true)), "FALSE" => found == Some(&json!(false)), _ => false },
                "NOT" => return want == "EXISTS" && found.is_none(),
                _ => {}
            }
            let Some(found) = found else { return false };
            if let (Some(a), Ok(b)) = (found.as_f64(), want.parse::<f64>()) {
                return match op.as_str() { "=" => a == b, "!=" => a != b, "<" => a < b, ">" => a > b, "<=" => a <= b, _ => a >= b };
            }
            let text = found.as_str().map_or_else(|| found.to_string(), String::from);
            let want = want.trim_matches('"');
            let same = match (want.strip_prefix('*'), want.strip_suffix('*')) {
                (Some(_), Some(_)) if want.len() > 1 => text.contains(want.trim_matches('*')),
                (Some(end), _) => text.ends_with(end),
                (_, Some(start)) => text.starts_with(start),
                _ => text == want,
            };
            match op.as_str() { "=" => same, "!=" => !same, _ => false }
        }
    }
}

fn page(name: &str, all: Vec<Value>, input: &Value) -> Result<Value> {
    let from: usize = input["nextToken"].as_str().map_or(Ok(0), |t| t.parse().map_err(|_| bad("The specified nextToken is invalid.")))?;
    let limit = input["limit"].as_u64().unwrap_or(50).clamp(1, 50) as usize;
    let more = all.len() > from + limit;
    let mut out = json!({});
    out[name] = all.into_iter().skip(from).take(limit).collect();
    if more {
        out["nextToken"] = json!((from + limit).to_string());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn filter_patterns() {
        let hit = |p: &str, line: &str| Filter::parse(p).unwrap().matches(line);
        assert!(hit("", "x") && hit("ERROR", "an ERROR here") && !hit("ERROR", "error"));
        assert!(hit("a \"b c\"", "b c a") && !hit("a \"b c\"", "b a c") && hit("?x ?y", "y") && !hit("a -b", "a b"));
        let line = r#"{"level": "error", "n": 5, "a": {"b": [1, {"c": "hello"}]}, "gone": null}"#;
        for p in ["{ $.level = \"error\" }", "{$.n>4}", "{ $.a.b[1].c = \"he*\" && ($.n = 1 || $.n <= 5) }", "{ $.gone IS NULL }", "{ $.nope NOT EXISTS }"] {
            assert!(hit(p, line), "{p}");
        }
        for p in ["{ $.level != \"error\" }", "{ $.n = 4 }", "{ $.nope = 1 }"] {
            assert!(!hit(p, line), "{p}");
        }
        assert!(Filter::parse("{ $.a = }").is_err());
    }
}
