//! X-Ray: collects trace segments from SDKs, and from Lambda, API Gateway and Step Functions here.
use crate::{error::{AwsError, Result}, kv::Kv, util::now_ms};
use axum::{body::{Body, to_bytes}, http::{Request, Response}};
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};
use std::{collections::{BTreeMap, BTreeSet, HashMap}, path::Path, sync::{Arc, Mutex, MutexGuard}};

const RULE: &str = "xray-rule";
/// AWS keeps traces for 30 days; a week is plenty here.
const KEEP: i64 = 7 * 86_400_000;

pub struct Xray {
    kv: Arc<Kv>,
    db: Mutex<Connection>,
}

/// The parts of an `X-Amzn-Trace-Id` header.
#[derive(Clone, Debug)]
pub struct Trace {
    pub root: String,
    pub parent: Option<String>,
    pub sampled: bool,
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].into()
}

impl Trace {
    /// Reads a header, or starts a new trace. `sample` decides when the header does not.
    pub fn read(header: Option<&str>, sample: bool) -> Trace {
        let get = |k: &str| header.and_then(|h| h.split(';').find_map(|p| p.trim().strip_prefix(k)?.strip_prefix('='))).filter(|v| !v.is_empty());
        let fresh = || format!("1-{:08x}-{}", now_ms() / 1000, &uuid::Uuid::new_v4().simple().to_string()[..24]);
        Trace { root: get("Root").map_or_else(fresh, String::from), parent: get("Parent").map(String::from), sampled: get("Sampled").map_or(sample, |s| s == "1") }
    }
    /// The header for whatever is called from inside segment `id`.
    pub fn header(&self, id: &str) -> String {
        format!("Root={};Parent={id};Sampled={}", self.root, u8::from(self.sampled))
    }
}

fn bad(m: impl Into<String>) -> AwsError {
    AwsError::new(400, "InvalidRequestException", m)
}

impl Xray {
    pub fn open(data_dir: &Path, kv: Arc<Kv>) -> Result<Arc<Xray>> {
        let db = Connection::open(data_dir.join("xray.db"))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
            CREATE TABLE IF NOT EXISTS segments(trace TEXT NOT NULL, id TEXT NOT NULL, at INTEGER NOT NULL, start REAL NOT NULL, body TEXT NOT NULL, PRIMARY KEY(trace, id));
            CREATE INDEX IF NOT EXISTS by_start ON segments(start);")?;
        Ok(Arc::new(Xray { kv, db: Mutex::new(db) }))
    }
    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub async fn watch(self: Arc<Self>) {
        loop {
            let _ = self.db().execute("DELETE FROM segments WHERE at<?", [now_ms() - KEEP]);
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        }
    }

    /// Does the X-Ray daemon's job: SDKs send it segments over UDP.
    pub async fn listen(self: Arc<Self>, socket: tokio::net::UdpSocket) {
        let mut buf = vec![0u8; 65536];
        while let Ok((n, _)) = socket.recv_from(&mut buf).await {
            let text = String::from_utf8_lossy(&buf[..n]);
            // A header line, a new line, then one segment.
            let body = text.split_once('\n').map_or(text.as_ref(), |(_, b)| b);
            if let Err(e) = self.add(body) {
                println!("xray could not read a segment: {}", e.message);
            }
        }
    }

    fn add(&self, text: &str) -> Result<()> {
        let v: Value = serde_json::from_str(text).map_err(|e| bad(format!("The segment is not valid JSON: {e}")))?;
        let (trace, id) = (v["trace_id"].as_str().unwrap_or(""), v["id"].as_str().unwrap_or(""));
        // Some SDKs use W3C trace IDs, which have the same digits without dashes.
        let trace = if trace.len() == 32 { format!("1-{}-{}", &trace[..8], &trace[8..]) } else { trace.to_string() };
        if trace.len() != 35 || id.len() != 16 || v["name"].as_str().is_none_or(str::is_empty) {
            return Err(bad("A segment needs a trace_id, a 16 character id and a name"));
        }
        let start = v["start_time"].as_f64().ok_or_else(|| bad("A segment needs a start_time"))?;
        // A finished segment replaces its in-progress version, whichever arrives last.
        let done = v["in_progress"] != true;
        self.db().execute("INSERT INTO segments VALUES(?1,?2,?3,?4,?5) ON CONFLICT(trace,id) DO UPDATE SET at=?3,start=?4,body=?5 WHERE ?6", params![trace, id, now_ms(), start, v.to_string(), done])?;
        Ok(())
    }

    /// Records a segment for a service here.
    pub fn put(&self, segment: Value) {
        if let Err(e) = self.add(&segment.to_string()) {
            println!("xray could not save a segment: {}", e.message);
        }
    }

    pub async fn handle(&self, req: Request<Body>) -> Response<Body> {
        let path = req.uri().path().trim_matches('/').to_string();
        let r = match to_bytes(req.into_body(), 10 << 20).await {
            Ok(b) if b.is_empty() => self.call(&path, &json!({})),
            Ok(b) => serde_json::from_slice(&b).map_err(|e| bad(format!("Could not parse the request: {e}"))).and_then(|v| self.call(&path, &v)),
            Err(_) => Err(bad("The request is too large")),
        };
        r.map_or_else(|e| e.json_response(), |v| Response::builder().header("content-type", "application/json").body(Body::from(v.to_string())).unwrap())
    }

    fn traces(&self, ids: &[String]) -> Result<Vec<(String, Vec<Value>)>> {
        let db = self.db();
        let mut q = db.prepare_cached("SELECT body FROM segments WHERE trace=? ORDER BY start")?;
        let mut out = vec![];
        for id in ids {
            let s = q.query_map([id], |r| r.get::<_, String>(0))?.filter_map(|t| serde_json::from_str(&t.ok()?).ok()).collect::<Vec<Value>>();
            if !s.is_empty() {
                out.push((id.clone(), s));
            }
        }
        Ok(out)
    }

    fn between(&self, input: &Value) -> Result<Vec<(String, Vec<Value>)>> {
        let time = |k: &str| input[k].as_f64().ok_or_else(|| bad(format!("{k} must be given")));
        let (from, to) = (time("StartTime")?, time("EndTime")?);
        if to < from {
            return Err(bad("EndTime must be after StartTime"));
        }
        let ids = {
            let db = self.db();
            let mut q = db.prepare("SELECT trace, MIN(start) s FROM segments GROUP BY trace HAVING s>=? AND s<=? ORDER BY s DESC LIMIT 5000")?;
            q.query_map(params![from, to], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?
        };
        self.traces(&ids)
    }

    pub fn call(&self, op: &str, input: &Value) -> Result<Value> {
        let page = |name: &str, all: Vec<Value>, size: usize| -> Result<Value> {
            let from: usize = input["NextToken"].as_str().map_or(Ok(0), |t| t.parse().map_err(|_| bad("Invalid NextToken")))?;
            let mut out = json!({});
            if all.len() > from + size {
                out["NextToken"] = json!((from + size).to_string());
            }
            out[name] = all.into_iter().skip(from).take(size).collect();
            Ok(out)
        };
        match op {
            "TraceSegments" => {
                let docs = input["TraceSegmentDocuments"].as_array().ok_or_else(|| bad("TraceSegmentDocuments must be given"))?;
                let bad: Vec<_> = docs.iter().filter_map(|d| {
                    let d = d.as_str().unwrap_or("");
                    let e = self.add(d).err()?;
                    let id = serde_json::from_str::<Value>(d).ok().and_then(|v| v["id"].as_str().map(String::from));
                    Some(json!({"Id": id, "ErrorCode": "InvalidSegment", "Message": e.message}))
                }).collect();
                Ok(json!({"UnprocessedTraceSegments": bad}))
            }
            "Traces" => {
                let ids: Vec<String> = input["TraceIds"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect();
                if ids.is_empty() || ids.len() > 5 {
                    return Err(bad("TraceIds takes 1 to 5 IDs"));
                }
                let found = self.traces(&ids)?;
                let lost: Vec<_> = ids.iter().filter(|i| !found.iter().any(|f| f.0 == **i)).collect();
                Ok(json!({"Traces": found.iter().map(|(id, s)| json!({"Id": id, "Duration": span(s).1, "LimitExceeded": false, "Segments": s.iter().map(|s| json!({"Id": s["id"], "Document": s.to_string()})).collect::<Vec<_>>()})).collect::<Vec<_>>(), "UnprocessedTraceIds": lost}))
            }
            "TraceSummaries" => {
                let filter = input["FilterExpression"].as_str().filter(|f| !f.trim().is_empty()).map(Filter::parse).transpose()?;
                let all = self.between(input)?;
                let n = all.len();
                let found: Vec<_> = all.iter().map(|(id, s)| (s, summary(id, s))).filter(|(s, x)| filter.as_ref().is_none_or(|f| f.holds(s, x))).map(|(_, x)| x).collect();
                let mut out = page("TraceSummaries", found, 100)?;
                out["TracesProcessedCount"] = json!(n);
                out["ApproximateTime"] = json!(now_ms() as f64 / 1000.0);
                Ok(out)
            }
            "ServiceGraph" => Ok(json!({"StartTime": input["StartTime"], "EndTime": input["EndTime"], "Services": graph(&self.between(input)?), "ContainsOldGroupVersions": false})),
            "TraceGraph" => {
                let ids: Vec<String> = input["TraceIds"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect();
                Ok(json!({"Services": graph(&self.traces(&ids)?)}))
            }
            "GetSamplingRules" | "SamplingRules" => {
                let mut all = vec![json!({"SamplingRule": {"RuleName": "Default", "RuleARN": "arn:aws:xray:us-east-1:000000000000:sampling-rule/Default", "ResourceARN": "*", "Priority": 10000, "FixedRate": 1.0, "ReservoirSize": 1, "ServiceName": "*", "ServiceType": "*", "Host": "*", "HTTPMethod": "*", "URLPath": "*", "Version": 1, "Attributes": {}}, "CreatedAt": 0.0, "ModifiedAt": 0.0})];
                if let Some(d) = self.kv.get(RULE, "Default")? {
                    all[0] = d;
                }
                all.extend(self.kv.list(RULE)?.into_iter().filter(|r| r["SamplingRule"]["RuleName"] != "Default"));
                Ok(json!({"SamplingRuleRecords": all}))
            }
            "CreateSamplingRule" => {
                let mut r = input["SamplingRule"].clone();
                let name = r["RuleName"].as_str().filter(|n| !n.is_empty()).ok_or_else(|| bad("RuleName must be given"))?.to_string();
                if self.kv.get(RULE, &name)?.is_some() || name == "Default" {
                    return Err(bad("A sampling rule with this name already exists"));
                }
                r["RuleARN"] = json!(format!("arn:aws:xray:us-east-1:000000000000:sampling-rule/{name}"));
                let now = now_ms() as f64 / 1000.0;
                let r = json!({"SamplingRule": r, "CreatedAt": now, "ModifiedAt": now});
                self.kv.put(RULE, &name, &r)?;
                Ok(json!({"SamplingRuleRecord": r}))
            }
            "UpdateSamplingRule" | "DeleteSamplingRule" => {
                let u = if op.starts_with('U') { &input["SamplingRuleUpdate"] } else { input };
                let name = u["RuleName"].as_str().or(u["RuleARN"].as_str().and_then(|a| a.rsplit('/').next())).unwrap_or("").to_string();
                let all = self.call("GetSamplingRules", &json!({}))?;
                let mut r = all["SamplingRuleRecords"].as_array().unwrap().iter().find(|r| r["SamplingRule"]["RuleName"] == name.as_str()).cloned().ok_or_else(|| bad("Sampling rule does not exist."))?;
                if op.starts_with('D') {
                    self.kv.delete(RULE, &name)?;
                } else {
                    for (k, v) in u.as_object().unwrap().iter().filter(|(_, v)| !v.is_null()) {
                        r["SamplingRule"][k] = v.clone();
                    }
                    r["ModifiedAt"] = json!(now_ms() as f64 / 1000.0);
                    self.kv.put(RULE, &name, &r)?;
                }
                Ok(json!({"SamplingRuleRecord": r}))
            }
            "SamplingTargets" => {
                let all = self.call("GetSamplingRules", &json!({}))?;
                let docs: Vec<_> = input["SamplingStatisticsDocuments"].as_array().into_iter().flatten().filter_map(|d| {
                    let r = all["SamplingRuleRecords"].as_array()?.iter().find(|r| r["SamplingRule"]["RuleName"] == d["RuleName"])?;
                    Some(json!({"RuleName": d["RuleName"], "FixedRate": r["SamplingRule"]["FixedRate"], "ReservoirQuota": r["SamplingRule"]["ReservoirSize"], "ReservoirQuotaTTL": now_ms() / 1000 + 10, "Interval": 10}))
                }).collect();
                Ok(json!({"SamplingTargetDocuments": docs, "LastRuleModification": now_ms() / 1000 - 60, "UnprocessedStatistics": []}))
            }
            "TelemetryRecords" => Ok(json!({})),
            "EncryptionConfig" => Ok(json!({"EncryptionConfig": {"Status": "ACTIVE", "Type": "NONE"}})),
            "Groups" => Ok(json!({"Groups": []})),
            _ => Err(AwsError::not_implemented(format!("xray: {op}"))),
        }
    }
}

/// When a trace started, and how long it took.
fn span(s: &[Value]) -> (f64, f64) {
    let start = s.iter().filter_map(|s| s["start_time"].as_f64()).fold(f64::INFINITY, f64::min);
    let end = s.iter().filter_map(|s| s["end_time"].as_f64()).fold(start, f64::max);
    (start, ((end - start) * 1000.0).round() / 1000.0)
}

/// Visits a segment and everything inside it.
fn each<'a>(s: &'a Value, f: &mut impl FnMut(&'a Value)) {
    f(s);
    for x in s["subsegments"].as_array().into_iter().flatten() {
        each(x, f);
    }
}

fn first(s: &[Value]) -> &Value {
    // The first segment whose parent is not part of the trace.
    let mut ids = BTreeSet::new();
    s.iter().for_each(|s| each(s, &mut |x| { ids.insert(x["id"].as_str().unwrap_or("")); }));
    s.iter().find(|s| s["parent_id"].as_str().is_none_or(|p| !ids.contains(p))).unwrap_or(&s[0])
}

fn kind_of(s: &Value) -> Value {
    s["origin"].as_str().map_or_else(|| if s["namespace"] == "aws" { json!(format!("AWS::{}", s["name"].as_str().unwrap_or(""))) } else { Value::Null }, |o| json!(o))
}

fn summary(id: &str, s: &[Value]) -> Value {
    let (start, duration) = span(s);
    let root = first(s);
    let (mut notes, mut services, mut users) = (Map::new(), BTreeMap::new(), BTreeSet::new());
    let (mut fault, mut error, mut throttle) = (false, false, false);
    for x in s {
        services.insert(x["name"].as_str().unwrap_or("").to_string(), json!({"Name": x["name"], "Names": [x["name"]], "AccountId": null, "Type": kind_of(x)}));
        users.extend(x["user"].as_str());
        (fault, error, throttle) = (fault | (x["fault"] == true), error | (x["error"] == true), throttle | (x["throttle"] == true));
        each(x, &mut |x| for (k, v) in x["annotations"].as_object().into_iter().flatten() {
            let value = match v { Value::Bool(b) => json!({"BooleanValue": b}), Value::Number(n) => json!({"NumberValue": n}), v => json!({"StringValue": v}) };
            let all = notes.entry(k.clone()).or_insert(json!([]));
            let entry = json!({"AnnotationValue": value, "ServiceIds": []});
            if !all.as_array().unwrap().contains(&entry) {
                all.as_array_mut().unwrap().push(entry);
            }
        });
    }
    let http = &root["http"];
    let mut h = json!({});
    for (to, v) in [("HttpURL", &http["request"]["url"]), ("HttpStatus", &http["response"]["status"]), ("HttpMethod", &http["request"]["method"]), ("UserAgent", &http["request"]["user_agent"]), ("ClientIp", &http["request"]["client_ip"])] {
        if !v.is_null() {
            h[to] = v.clone();
        }
    }
    json!({
        "Id": id, "StartTime": start, "Duration": duration, "ResponseTime": span(std::slice::from_ref(root)).1, "HasFault": fault, "HasError": error, "HasThrottle": throttle, "IsPartial": s.iter().any(|s| s["in_progress"] == true),
        "Http": h, "Annotations": notes, "Users": users.iter().map(|u| json!({"UserName": u, "ServiceIds": []})).collect::<Vec<_>>(), "ServiceIds": services.values().collect::<Vec<_>>(), "ResourceARNs": [], "InstanceIds": [], "AvailabilityZones": [],
        "EntryPoint": {"Name": root["name"], "Names": [root["name"]], "Type": kind_of(root)}, "FaultRootCauses": [], "ErrorRootCauses": [], "ResponseTimeRootCauses": [], "Revision": 1, "MatchedEventTime": start
    })
}

#[derive(Default)]
struct Node {
    name: String,
    kind: Value,
    root: bool,
    first: f64,
    last: f64,
    /// Totals: all, faults, errors, throttles, seconds.
    n: (u64, u64, u64, u64, f64),
    edges: BTreeMap<usize, (u64, u64, u64, u64, f64)>,
}

/// Works out which service called which.
fn graph(traces: &[(String, Vec<Value>)]) -> Vec<Value> {
    let mut nodes: Vec<Node> = vec![];
    let mut index: HashMap<(String, String), usize> = HashMap::new();
    let count = |t: &mut (u64, u64, u64, u64, f64), s: &Value| {
        t.0 += 1;
        t.1 += u64::from(s["fault"] == true);
        t.2 += u64::from(s["error"] == true);
        t.3 += u64::from(s["throttle"] == true);
        t.4 += (s["end_time"].as_f64().unwrap_or(0.0) - s["start_time"].as_f64().unwrap_or(0.0)).max(0.0);
    };
    let mut node = |nodes: &mut Vec<Node>, s: &Value, kind: Value| {
        let name = s["name"].as_str().unwrap_or("").to_string();
        let i = *index.entry((name.clone(), kind.to_string())).or_insert_with(|| {
            nodes.push(Node { name, kind, first: f64::INFINITY, ..Default::default() });
            nodes.len() - 1
        });
        let start = s["start_time"].as_f64().unwrap_or(0.0);
        nodes[i].first = nodes[i].first.min(start);
        nodes[i].last = nodes[i].last.max(s["end_time"].as_f64().unwrap_or(start));
        i
    };
    for (_, segments) in traces {
        // Which segment each piece belongs to.
        let mut owner: HashMap<&str, usize> = HashMap::new();
        let mut at = vec![];
        for s in segments.iter().filter(|s| s["type"] != "subsegment") {
            let i = node(&mut nodes, s, kind_of(s));
            count(&mut nodes[i].n, s);
            each(s, &mut |x| { owner.insert(x["id"].as_str().unwrap_or(""), i); });
            at.push((s, i));
        }
        // Subsegments sent on their own belong to the segment above them.
        for _ in 0..3 {
            for s in segments.iter().filter(|s| s["type"] == "subsegment") {
                if let Some(i) = s["parent_id"].as_str().and_then(|p| owner.get(p).copied()) {
                    each(s, &mut |x| { owner.insert(x["id"].as_str().unwrap_or(""), i); });
                }
            }
        }
        let mut answered = BTreeSet::new();
        for (s, i) in &at {
            match s["parent_id"].as_str().and_then(|p| { answered.insert(p); owner.get(p).copied() }) {
                Some(from) if from != *i => count(nodes[from].edges.entry(*i).or_default(), s),
                Some(_) => {}
                None => nodes[*i].root = true,
            }
        }
        // Calls to services that sent no segment of their own, such as a database.
        for s in segments {
            let mut calls = vec![];
            each(s, &mut |x| if matches!(x["namespace"].as_str(), Some("aws" | "remote")) && !answered.contains(x["id"].as_str().unwrap_or("")) { calls.push(x) });
            for x in calls {
                let Some(from) = owner.get(x["id"].as_str().unwrap_or("")).copied() else { continue };
                let kind = if x["namespace"] == "aws" { kind_of(x) } else { json!("remote") };
                let to = node(&mut nodes, x, kind);
                count(&mut nodes[to].n, x);
                count(nodes[from].edges.entry(to).or_default(), x);
            }
        }
    }
    let stats = |t: &(u64, u64, u64, u64, f64)| json!({"OkCount": t.0 - (t.1 + t.2).min(t.0), "ErrorStatistics": {"ThrottleCount": t.3, "OtherCount": t.2.saturating_sub(t.3), "TotalCount": t.2}, "FaultStatistics": {"OtherCount": t.1, "TotalCount": t.1}, "TotalCount": t.0, "TotalResponseTime": t.4});
    nodes.iter().enumerate().map(|(i, n)| json!({
        "ReferenceId": i, "Name": n.name, "Names": [n.name], "Root": n.root, "Type": n.kind, "State": "active", "StartTime": n.first, "EndTime": n.last, "SummaryStatistics": stats(&n.n), "DurationHistogram": [], "ResponseTimeHistogram": [],
        "Edges": n.edges.iter().map(|(to, t)| json!({"ReferenceId": to, "StartTime": n.first, "EndTime": n.last, "SummaryStatistics": stats(t), "ResponseTimeHistogram": [], "Aliases": []})).collect::<Vec<_>>()
    })).collect()
}

/// A filter expression such as `service("api") AND responsetime > 1`.
enum Filter {
    And(Box<Filter>, Box<Filter>),
    Or(Box<Filter>, Box<Filter>),
    Not(Box<Filter>),
    Is(String, Option<(String, String)>),
}

impl Filter {
    fn parse(text: &str) -> Result<Filter> {
        let mut t: Vec<String> = vec![];
        let (mut now, mut quote) = (String::new(), None);
        for c in text.chars() {
            if let Some(q) = quote {
                now.push(c);
                if c == q { quote = None }
                continue;
            }
            // service("x") and annotation[x] stay in one piece.
            let inside = (now.starts_with("service(") || now.starts_with("edge(") || now.starts_with("annotation[")) && !now.ends_with([')', ']']);
            match c {
                '"' | '\'' => { quote = Some(c); now.push(c) }
                _ if inside => now.push(c),
                '(' if matches!(now.as_str(), "service" | "edge") => now.push(c),
                c if c.is_whitespace() => if !now.is_empty() { t.push(std::mem::take(&mut now)) },
                '(' | ')' | '!' | '=' | '<' | '>' => {
                    if c == '=' && now.is_empty() && t.last().is_some_and(|l| matches!(l.as_str(), "!" | "<" | ">")) {
                        t.last_mut().unwrap().push('=');
                        continue;
                    }
                    if !now.is_empty() { t.push(std::mem::take(&mut now)) }
                    t.push(c.into());
                }
                _ => now.push(c),
            }
        }
        if !now.is_empty() { t.push(now) }
        let mut at = 0;
        let f = Self::or(&t, &mut at, 0)?;
        if at < t.len() { Err(bad(format!("Invalid filter expression near {}", t[at]))) } else { Ok(f) }
    }
    fn or(t: &[String], at: &mut usize, deep: usize) -> Result<Filter> {
        if deep > 30 { return Err(bad("The filter expression is too deeply nested")) }
        let mut left = Self::and(t, at, deep)?;
        while t.get(*at).is_some_and(|w| w.eq_ignore_ascii_case("or") || w == "||") {
            *at += 1;
            left = Filter::Or(Box::new(left), Box::new(Self::and(t, at, deep)?));
        }
        Ok(left)
    }
    fn and(t: &[String], at: &mut usize, deep: usize) -> Result<Filter> {
        let mut left = Self::one(t, at, deep)?;
        while t.get(*at).is_some_and(|w| w.eq_ignore_ascii_case("and") || w == "&&") {
            *at += 1;
            left = Filter::And(Box::new(left), Box::new(Self::one(t, at, deep)?));
        }
        Ok(left)
    }
    fn one(t: &[String], at: &mut usize, deep: usize) -> Result<Filter> {
        let w = t.get(*at).ok_or_else(|| bad("The filter expression ends too early"))?;
        *at += 1;
        match w.as_str() {
            "!" => return Ok(Filter::Not(Box::new(Self::one(t, at, deep + 1)?))),
            "(" => {
                let f = Self::or(t, at, deep + 1)?;
                *at += 1;
                return if t.get(*at - 1).is_some_and(|c| c == ")") { Ok(f) } else { Err(bad("A bracket is missing in the filter expression")) };
            }
            _ => {}
        }
        let known = ["service(", "annotation.", "annotation[", "http."].iter().any(|p| w.starts_with(p)) || matches!(w.as_str(), "ok" | "error" | "fault" | "throttle" | "partial" | "responsetime" | "duration" | "user" | "name");
        if !known {
            return Err(AwsError::not_implemented(format!("The X-Ray filter {w}")));
        }
        let op = t.get(*at).map(|o| o.to_uppercase()).filter(|o| matches!(o.as_str(), "=" | "!=" | "<" | ">" | "<=" | ">=" | "CONTAINS" | "BEGINSWITH" | "ENDSWITH"));
        let Some(op) = op else { return Ok(Filter::Is(w.clone(), None)) };
        let v = t.get(*at + 1).ok_or_else(|| bad("The filter expression ends too early"))?;
        *at += 2;
        Ok(Filter::Is(w.clone(), Some((op, v.trim_matches(['"', '\'']).into()))))
    }
    fn holds(&self, s: &[Value], x: &Value) -> bool {
        let (key, test) = match self {
            Filter::And(a, b) => return a.holds(s, x) && b.holds(s, x),
            Filter::Or(a, b) => return a.holds(s, x) || b.holds(s, x),
            Filter::Not(a) => return !a.holds(s, x),
            Filter::Is(k, t) => (k.as_str(), t),
        };
        let found: Vec<Value> = match key {
            "ok" => vec![json!(!(x["HasFault"] == true || x["HasError"] == true || x["HasThrottle"] == true))],
            "error" => vec![x["HasError"].clone()],
            "fault" => vec![x["HasFault"].clone()],
            "throttle" => vec![x["HasThrottle"].clone()],
            "partial" => vec![x["IsPartial"].clone()],
            "responsetime" => vec![x["ResponseTime"].clone()],
            "duration" => vec![x["Duration"].clone()],
            "name" => s.iter().map(|s| s["name"].clone()).collect(),
            "user" => s.iter().map(|s| s["user"].clone()).filter(|v| !v.is_null()).collect(),
            "http.status" => vec![x["Http"]["HttpStatus"].clone()],
            "http.url" => vec![x["Http"]["HttpURL"].clone()],
            "http.method" => vec![x["Http"]["HttpMethod"].clone()],
            "http.useragent" => vec![x["Http"]["UserAgent"].clone()],
            "http.clientip" => vec![x["Http"]["ClientIp"].clone()],
            k if k.starts_with("service(") => {
                let name = k[8..].trim_end_matches(')').trim_matches(['"', '\'']);
                return s.iter().any(|s| name.is_empty() || s["name"] == name);
            }
            k => {
                let k = k.trim_start_matches("annotation").trim_matches(['.', '[', ']', '"', '\'']);
                x["Annotations"][k].as_array().into_iter().flatten().filter_map(|a| a["AnnotationValue"].as_object()?.values().next().cloned()).collect()
            }
        };
        let found: Vec<_> = found.into_iter().filter(|v| !v.is_null()).collect();
        let Some((op, want)) = test else { return found.iter().any(|v| *v != false) };
        found.iter().any(|v| {
            if let (Some(a), Ok(b)) = (v.as_f64(), want.parse::<f64>()) {
                return match op.as_str() { "=" => a == b, "!=" => a != b, "<" => a < b, ">" => a > b, "<=" => a <= b, ">=" => a >= b, _ => false };
            }
            let a = v.as_str().map_or_else(|| v.to_string(), String::from);
            match op.as_str() { "=" => a == *want, "!=" => a != *want, "CONTAINS" => a.contains(want), "BEGINSWITH" => a.starts_with(want), "ENDSWITH" => a.ends_with(want), _ => false }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn filters_and_graph() {
        let s = vec![
            json!({"trace_id": "t", "id": "a", "name": "api", "start_time": 1.0, "end_time": 3.0, "annotations": {"n": 5}, "http": {"response": {"status": 200}}, "subsegments": [{"id": "b", "name": "DynamoDB", "namespace": "aws", "start_time": 1.0, "end_time": 2.0}, {"id": "c", "name": "worker", "namespace": "remote", "start_time": 1.0, "end_time": 2.0}]}),
            json!({"trace_id": "t", "id": "d", "parent_id": "c", "name": "worker", "start_time": 1.5, "end_time": 2.0, "fault": true}),
        ];
        let x = summary("t", &s);
        for f in ["service(\"api\") AND fault", "duration >= 2 && !ok", "annotation.n = 5", "annotation[n]>4 and (http.status = 200 or error)", "name BEGINSWITH \"wor\""] {
            assert!(Filter::parse(f).unwrap().holds(&s, &x), "{f}");
        }
        for f in ["service(\"x\")", "ok", "http.status != 200"] {
            assert!(!Filter::parse(f).unwrap().holds(&s, &x), "{f}");
        }
        assert!(Filter::parse("fault AND").is_err() && Filter::parse("nonsense").is_err());
        let g = graph(&[("t".into(), s)]);
        assert_eq!(g.iter().map(|n| n["Name"].as_str().unwrap()).collect::<Vec<_>>(), ["api", "worker", "DynamoDB"]);
        assert_eq!(g[0]["Edges"].as_array().unwrap().iter().map(|e| e["ReferenceId"].as_u64().unwrap()).collect::<Vec<_>>(), [1, 2]);
        assert_eq!((&g[1]["SummaryStatistics"]["FaultStatistics"]["TotalCount"], &g[0]["Root"]), (&json!(1), &json!(true)));
    }
}
