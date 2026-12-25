//! EventBridge: buses, rules, schedules, archives and replays.
use crate::{
    Scope, awsjson,
    error::{AwsError, Result, err},
    kv::Kv,
    pattern,
    recent::Recent,
    schedule::{self, Schedule},
    sqs::{Outgoing, Sqs},
    targets::{Extra, Targets},
    util::{iso, now_ms},
};
use axum::{body::Body, http::{Request, Response}};
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};
use std::{collections::HashMap, path::Path, sync::{Arc, Mutex, MutexGuard}, time::Duration};

const BUS: &str = "events-bus";
const RULE: &str = "events-rule";
const ARCHIVE: &str = "events-archive";
const REPLAY: &str = "events-replay";
const MAX_BYTES: usize = 1 << 20;
/// Enough for real designs, and stops buses that forward to each other in a circle.
const MAX_HOPS: u8 = 5;

pub struct Events {
    kv: Arc<Kv>,
    sqs: Arc<Sqs>,
    targets: Arc<Targets>,
    archive: Mutex<Connection>,
    pub recent: Recent,
}

fn invalid(m: impl Into<String>) -> AwsError {
    AwsError::new(400, "ValidationException", m)
}
fn missing(what: String) -> AwsError {
    AwsError::new(400, "ResourceNotFoundException", format!("{what} does not exist."))
}
fn need<'a>(v: &'a Value, name: &str) -> Result<&'a str> {
    v[name].as_str().filter(|s| !s.is_empty()).ok_or_else(|| invalid(format!("Parameter {name} is required.")))
}
fn seconds(ms: &Value) -> Value {
    json!(ms.as_i64().unwrap_or(0) as f64 / 1000.0)
}
fn valid_name(n: &str, max: usize) -> bool {
    !n.is_empty() && n.len() <= max && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
}
fn parse_pattern(text: &str) -> Result<Value> {
    let bad = |why: String| AwsError::new(400, "InvalidEventPatternException", format!("Event pattern is not valid. Reason: {why}"));
    let p = serde_json::from_str(text).map_err(|e| bad(e.to_string()))?;
    pattern::validate(&p).map_err(bad)?;
    Ok(p)
}
/// Copies the fields that are present.
fn pick(from: &Value, names: &[&str]) -> Value {
    Value::Object(names.iter().filter(|n| !from[**n].is_null()).map(|n| (n.to_string(), from[*n].clone())).collect())
}
impl Events {
    pub fn open(data_dir: &Path, kv: Arc<Kv>, targets: Arc<Targets>) -> Result<Arc<Events>> {
        let db = Connection::open(data_dir.join("events.db"))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
            CREATE TABLE IF NOT EXISTS archived(archive TEXT NOT NULL, at INTEGER NOT NULL, event TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS by_time ON archived(archive, at);")?;
        Ok(Arc::new(Events { kv, sqs: targets.sqs.clone(), targets, archive: Mutex::new(db), recent: Recent::default() }))
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.archive.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs scheduled rules. Runs missed while the emulator was off are not made up.
    pub async fn watch(self: Arc<Self>) {
        let mut due: HashMap<String, i64> = HashMap::new();
        let mut minute = now_ms() / 60_000;
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let now = now_ms();
            let new_minute = now / 60_000 != minute;
            minute = now / 60_000;
            let rules = self.kv.list(RULE).unwrap_or_default();
            let mut next = HashMap::new();
            for r in rules.iter().filter(|r| r["State"] == "ENABLED") {
                let Some(s) = r["ScheduleExpression"].as_str().and_then(schedule::parse) else { continue };
                let run = match s {
                    Schedule::Rate(every) => {
                        // The key includes the expression, so changing it starts the clock again.
                        let key = format!("{} {}", r["Arn"], r["ScheduleExpression"]);
                        let at = due.get(&key).copied().unwrap_or(now + every * 1000);
                        let run = now >= at;
                        next.insert(key, if run { (at + every * 1000).max(now) } else { at });
                        run
                    }
                    Schedule::Cron(c) => new_minute && c.runs_at(time::OffsetDateTime::now_utc()),
                };
                if run {
                    let arn = r["Arn"].as_str().unwrap_or("");
                    let mut part = arn.split(':').skip(3);
                    let (region, account) = (part.next().unwrap_or(""), part.next().unwrap_or(""));
                    let event = envelope("aws.events", "Scheduled Event", account, region, now, json!([arn]), json!({}));
                    self.record(&event, arn);
                    self.run(r, &event, 0);
                }
            }
            due = next;
        }
    }

    pub async fn handle(&self, req: Request<Body>, scope: &Scope) -> Response<Body> {
        let result = match awsjson::read(req, 16 << 20).await {
            Ok((op, input)) => self.call(&op, &input, scope),
            Err(e) => Err(e),
        };
        result.map_or_else(|e| e.json_response(), |v| awsjson::reply(&v))
    }

    fn bus_arn(&self, name: &Value, scope: &Scope) -> String {
        match name.as_str().unwrap_or("default") {
            arn if arn.starts_with("arn:") => arn.into(),
            name => format!("arn:aws:events:{}:{}:event-bus/{name}", scope.region, scope.account()),
        }
    }

    /// Every region has a default bus without anyone creating it.
    fn bus(&self, arn: &str) -> Result<Value> {
        let name = arn.split_once("event-bus/").map_or("", |a| a.1);
        match self.kv.get(BUS, arn)? {
            Some(b) => Ok(b),
            None if name == "default" => Ok(json!({"Name": "default", "Arn": arn, "created": 0, "modified": 0})),
            None => Err(missing(format!("Event bus {name}"))),
        }
    }

    fn rules(&self, bus: &str) -> Result<Vec<Value>> {
        Ok(self.kv.list(RULE)?.into_iter().filter(|r| r["bus"] == bus).collect())
    }

    fn rule(&self, bus: &str, name: &str) -> Result<Value> {
        self.bus(bus)?;
        self.kv.get(RULE, &format!("{bus} {name}"))?.ok_or_else(|| missing(format!("Rule {name}")))
    }

    fn save_rule(&self, r: &Value) -> Result<()> {
        self.kv.put(RULE, &format!("{} {}", r["bus"].as_str().unwrap(), r["Name"].as_str().unwrap()), r)
    }

    fn call(&self, op: &str, input: &Value, scope: &Scope) -> Result<Value> {
        let bus = self.bus_arn(&input["EventBusName"], scope);
        let arn = |rest: String| format!("arn:aws:events:{}:{}:{rest}", scope.region, scope.account());
        let here = arn(String::new());
        let is_here = |v: &Value| v["Arn"].as_str().is_some_and(|a| a.starts_with(&here));
        const BUS_FIELDS: &[&str] = &["Description", "KmsKeyIdentifier", "DeadLetterConfig", "LogConfig"];
        const RULE_FIELDS: &[&str] = &["Name", "Arn", "EventPattern", "ScheduleExpression", "State", "Description", "RoleArn", "EventBusName"];
        match op {
            "PutEvents" => {
                let entries = input["Entries"].as_array().filter(|e| (1..=10).contains(&e.len())).ok_or_else(|| invalid("1 validation error detected: Value at 'entries' failed to satisfy constraint: Member must have length between 1 and 10"))?;
                let size: usize = entries.iter().map(|e| ["Source", "DetailType", "Detail"].iter().map(|k| e[*k].as_str().map_or(0, str::len)).sum::<usize>()).sum();
                if size > MAX_BYTES {
                    return Err(invalid("Total size of the entries in the request is over the limit."));
                }
                let results: Vec<_> = entries.iter().map(|e| match self.accept(e, scope) {
                    Ok(id) => json!({"EventId": id}),
                    Err((code, message)) => json!({"ErrorCode": code, "ErrorMessage": message}),
                }).collect();
                Ok(json!({"FailedEntryCount": results.iter().filter(|r| !r["ErrorCode"].is_null()).count(), "Entries": results}))
            }
            "TestEventPattern" => {
                let p = parse_pattern(need(input, "EventPattern")?)?;
                let e: Value = serde_json::from_str(need(input, "Event")?).map_err(|_| invalid("Parameter Event is not valid."))?;
                if ["id", "detail-type", "source", "account", "time", "region"].iter().any(|k| e[*k].is_null()) {
                    return Err(invalid("Parameter Event is not valid. It needs id, detail-type, source, account, time and region."));
                }
                Ok(json!({"Result": pattern::matches(&p, &e)}))
            }
            "CreateEventBus" => {
                let name = need(input, "Name")?;
                if !valid_name(name, 256) || name.contains('/') || name == "default" {
                    return err(400, if name == "default" { "ResourceAlreadyExistsException" } else { "ValidationException" }, format!("Event bus name {name} cannot be used."));
                }
                let arn = arn(format!("event-bus/{name}"));
                if self.kv.get(BUS, &arn)?.is_some() {
                    return err(400, "ResourceAlreadyExistsException", format!("Event bus {name} already exists."));
                }
                let mut b = pick(input, BUS_FIELDS);
                let mut out = b.clone();
                (b["Name"], b["Arn"], b["created"], b["modified"]) = (json!(name), json!(arn), json!(now_ms()), json!(now_ms()));
                b["Tags"] = json!(input["Tags"].as_array().cloned().unwrap_or_default());
                self.kv.put(BUS, &arn, &b)?;
                out["EventBusArn"] = json!(arn);
                Ok(out)
            }
            "DescribeEventBus" | "UpdateEventBus" => {
                let arn = self.bus_arn(&input["Name"], scope);
                let mut b = self.bus(&arn)?;
                if op == "UpdateEventBus" {
                    for (k, v) in pick(input, BUS_FIELDS).as_object().unwrap() {
                        b[k] = v.clone();
                    }
                    b["modified"] = json!(now_ms());
                    self.kv.put(BUS, &arn, &b)?;
                }
                Ok(describe_bus(&b))
            }
            "ListEventBuses" => {
                let default = arn("event-bus/default".into());
                let mut all = vec![self.bus(&default)?];
                all.extend(self.kv.list(BUS)?.into_iter().filter(|b| is_here(b) && b["Arn"] != default.as_str()));
                page("EventBuses", all.iter().filter(|b| starts(b, "Name", input)).map(describe_bus).collect(), input)
            }
            "DeleteEventBus" => {
                let arn = self.bus_arn(&input["Name"], scope);
                if arn.ends_with("/default") {
                    return Err(invalid("Cannot delete event bus default."));
                }
                if !self.rules(&arn)?.is_empty() {
                    return Err(invalid("Event bus can't be deleted since it has rules."));
                }
                self.kv.delete(BUS, &arn)?;
                Ok(json!({}))
            }
            "PutRule" => {
                let name = need(input, "Name")?;
                if !valid_name(name, 64) || name.contains('/') {
                    return Err(invalid(format!("Rule name {name} is not valid.")));
                }
                let b = self.bus(&bus)?;
                if input["EventPattern"].as_str().is_none_or(str::is_empty) && input["ScheduleExpression"].as_str().is_none_or(str::is_empty) {
                    return Err(invalid("Parameter(s) EventPattern or ScheduleExpression must be specified."));
                }
                if let Some(p) = input["EventPattern"].as_str().filter(|p| !p.is_empty()) {
                    parse_pattern(p)?;
                }
                if let Some(s) = input["ScheduleExpression"].as_str().filter(|s| !s.is_empty()) {
                    if b["Name"] != "default" {
                        return Err(invalid("ScheduleExpression is supported only on the default event bus."));
                    }
                    schedule::parse(s).ok_or_else(|| invalid("Parameter ScheduleExpression is not valid."))?;
                }
                let state = input["State"].as_str().unwrap_or("ENABLED");
                if !matches!(state, "ENABLED" | "DISABLED" | "ENABLED_WITH_ALL_CLOUDTRAIL_MANAGEMENT_EVENTS") {
                    return Err(invalid("Parameter State is not valid."));
                }
                let old = self.kv.get(RULE, &format!("{bus} {name}"))?.unwrap_or_default();
                let mut r = pick(input, &["Name", "EventPattern", "ScheduleExpression", "Description", "RoleArn"]);
                let path = if b["Name"] == "default" { name.to_string() } else { format!("{}/{name}", b["Name"].as_str().unwrap()) };
                (r["Arn"], r["State"], r["EventBusName"], r["bus"]) = (json!(arn(format!("rule/{path}"))), json!(state), b["Name"].clone(), json!(bus));
                r["Targets"] = json!(old["Targets"].as_array().cloned().unwrap_or_default());
                r["Tags"] = json!(old["Tags"].as_array().or(input["Tags"].as_array()).cloned().unwrap_or_default());
                self.save_rule(&r)?;
                Ok(json!({"RuleArn": r["Arn"]}))
            }
            "DescribeRule" => Ok(pick(&self.rule(&bus, need(input, "Name")?)?, RULE_FIELDS)),
            "ListRules" => {
                self.bus(&bus)?;
                page("Rules", self.rules(&bus)?.iter().filter(|r| starts(r, "Name", input)).map(|r| pick(r, RULE_FIELDS)).collect(), input)
            }
            "EnableRule" | "DisableRule" => {
                let mut r = self.rule(&bus, need(input, "Name")?)?;
                r["State"] = json!(if op == "EnableRule" { "ENABLED" } else { "DISABLED" });
                self.save_rule(&r)?;
                Ok(json!({}))
            }
            "DeleteRule" => {
                let name = need(input, "Name")?;
                if let Ok(r) = self.rule(&bus, name) {
                    if !r["Targets"].as_array().unwrap().is_empty() {
                        return Err(invalid("Rule can't be deleted since it has targets."));
                    }
                    self.kv.delete(RULE, &format!("{bus} {name}"))?;
                }
                Ok(json!({}))
            }
            "PutTargets" => {
                let mut r = self.rule(&bus, need(input, "Rule")?)?;
                let new = input["Targets"].as_array().filter(|t| !t.is_empty()).ok_or_else(|| invalid("Parameter Targets is required."))?;
                for t in new {
                    let (id, to) = (need(t, "Id")?, need(t, "Arn")?);
                    if to.contains(":ecs:") {
                        if t["EcsParameters"]["TaskDefinitionArn"].is_null() {
                            return Err(invalid(format!("Parameter EcsParameters must be specified for target: {id}.")));
                        }
                    } else if !Targets::supported(to) {
                        return Err(AwsError::not_implemented(format!("Sending events to {to}")));
                    }
                    if ["Input", "InputPath", "InputTransformer"].iter().filter(|k| !t[**k].is_null()).count() > 1 {
                        return Err(invalid(format!("Only one of Input, InputPath, or InputTransformer must be provided for target {id}.")));
                    }
                    if let Some(i) = t["Input"].as_str() && serde_json::from_str::<Value>(i).is_err() {
                        return Err(invalid(format!("JSON syntax error in input for target {id}.")));
                    }
                    if to.ends_with(".fifo") && to.contains(":sqs:") && t["SqsParameters"]["MessageGroupId"].is_null() {
                        return Err(invalid(format!("Parameter(s) SqsParameters must be specified for target: {id}.")));
                    }
                }
                let all = r["Targets"].as_array_mut().unwrap();
                all.retain(|t| !new.iter().any(|n| n["Id"] == t["Id"]));
                all.extend(new.iter().cloned());
                if all.len() > 5 {
                    return err(400, "LimitExceededException", "The requested resource exceeds the maximum number allowed.");
                }
                self.save_rule(&r)?;
                Ok(json!({"FailedEntryCount": 0, "FailedEntries": []}))
            }
            "RemoveTargets" => {
                let mut r = self.rule(&bus, need(input, "Rule")?)?;
                let ids = input["Ids"].as_array().cloned().unwrap_or_default();
                let all = r["Targets"].as_array_mut().unwrap();
                let failed: Vec<_> = ids.iter().filter(|id| !all.iter().any(|t| t["Id"] == **id))
                    .map(|id| json!({"TargetId": id, "ErrorCode": "ResourceNotFoundException", "ErrorMessage": "The target does not exist."})).collect();
                all.retain(|t| !ids.contains(&t["Id"]));
                self.save_rule(&r)?;
                Ok(json!({"FailedEntryCount": failed.len(), "FailedEntries": failed}))
            }
            "ListTargetsByRule" => page("Targets", self.rule(&bus, need(input, "Rule")?)?["Targets"].as_array().unwrap().clone(), input),
            "ListRuleNamesByTarget" => {
                let to = need(input, "TargetArn")?;
                page("RuleNames", self.rules(&bus)?.iter().filter(|r| r["Targets"].as_array().unwrap().iter().any(|t| t["Arn"] == to)).map(|r| r["Name"].clone()).collect(), input)
            }
            "CreateArchive" => {
                let name = need(input, "ArchiveName")?;
                let arn = arn(format!("archive/{name}"));
                if !valid_name(name, 48) || name.contains('/') {
                    return Err(invalid("Parameter ArchiveName is not valid."));
                }
                self.bus(need(input, "EventSourceArn")?)?;
                if self.kv.get(ARCHIVE, &arn)?.is_some() {
                    return err(400, "ResourceAlreadyExistsException", format!("Archive {name} already exists."));
                }
                if let Some(p) = input["EventPattern"].as_str() {
                    parse_pattern(p)?;
                }
                let mut a = pick(input, &["ArchiveName", "EventSourceArn", "Description", "EventPattern", "RetentionDays"]);
                (a["Arn"], a["created"]) = (json!(arn), json!(now_ms()));
                self.kv.put(ARCHIVE, &arn, &a)?;
                Ok(json!({"ArchiveArn": arn, "State": "ENABLED", "CreationTime": seconds(&a["created"])}))
            }
            "DescribeArchive" => self.describe_archive(&self.kv.get(ARCHIVE, &arn(format!("archive/{}", need(input, "ArchiveName")?)))?.ok_or_else(|| missing("Archive".into()))?),
            "ListArchives" => {
                let all = self.kv.list(ARCHIVE)?.iter().filter(|a| is_here(a) && starts(a, "ArchiveName", input) && (input["EventSourceArn"].is_null() || a["EventSourceArn"] == input["EventSourceArn"]))
                    .map(|a| self.describe_archive(a)).collect::<Result<_>>()?;
                page("Archives", all, input)
            }
            "DeleteArchive" => {
                let arn = arn(format!("archive/{}", need(input, "ArchiveName")?));
                self.kv.get(ARCHIVE, &arn)?.ok_or_else(|| missing("Archive".into()))?;
                self.kv.delete(ARCHIVE, &arn)?;
                self.db().execute("DELETE FROM archived WHERE archive=?", [arn])?;
                Ok(json!({}))
            }
            "StartReplay" => self.replay(input, arn(format!("replay/{}", need(input, "ReplayName")?))),
            "DescribeReplay" => Ok(describe_replay(&self.kv.get(REPLAY, &arn(format!("replay/{}", need(input, "ReplayName")?)))?.ok_or_else(|| missing("Replay".into()))?)),
            "ListReplays" => page("Replays", self.kv.list(REPLAY)?.iter().filter(|r| is_here(r) && starts(r, "ReplayName", input)).map(describe_replay).collect(), input),
            "TagResource" | "UntagResource" | "ListTagsForResource" => {
                let arn = need(input, "ResourceARN")?;
                let (kind, id, mut v) = match self.kv.get(BUS, arn)? {
                    Some(b) => (BUS, arn.to_string(), b),
                    None => {
                        let r = self.kv.list(RULE)?.into_iter().find(|r| r["Arn"] == arn).ok_or_else(|| missing("Resource".into()))?;
                        (RULE, format!("{} {}", r["bus"].as_str().unwrap(), r["Name"].as_str().unwrap()), r)
                    }
                };
                if op == "ListTagsForResource" {
                    return Ok(json!({"Tags": v["Tags"].as_array().cloned().unwrap_or_default()}));
                }
                let new = input["Tags"].as_array().cloned().unwrap_or_default();
                let mut tags = v["Tags"].as_array().cloned().unwrap_or_default();
                tags.retain(|t| !new.iter().any(|n| n["Key"] == t["Key"]) && !input["TagKeys"].as_array().is_some_and(|k| k.contains(&t["Key"])));
                tags.extend(new);
                v["Tags"] = json!(tags);
                self.kv.put(kind, &id, &v)?;
                Ok(json!({}))
            }
            _ => Err(AwsError::not_implemented(format!("events:{op}"))),
        }
    }

    /// Checks one entry of PutEvents and sends it on.
    fn accept(&self, e: &Value, scope: &Scope) -> std::result::Result<String, (&'static str, String)> {
        for k in ["Source", "DetailType", "Detail"] {
            if e[k].as_str().is_none_or(str::is_empty) {
                return Err(("InvalidArgument", format!("Parameter {k} is not valid. Reason: {k} is a required argument.")));
            }
        }
        let source = e["Source"].as_str().unwrap();
        if source.starts_with("aws.") {
            return Err(("NotAuthorizedForSourceException", "Not authorized for the source.".into()));
        }
        let detail: Value = serde_json::from_str(e["Detail"].as_str().unwrap()).ok().filter(Value::is_object).ok_or(("MalformedDetail", "Detail is malformed.".to_string()))?;
        let at = e["Time"].as_f64().map_or(now_ms(), |t| (t * 1000.0) as i64);
        let resources = json!(e["Resources"].as_array().cloned().unwrap_or_default());
        let event = envelope(source, e["DetailType"].as_str().unwrap(), scope.account(), &scope.region, at, resources, detail);
        let bus = self.bus_arn(&e["EventBusName"], scope);
        self.record(&event, &bus);
        self.put(&bus, &event, 0);
        Ok(event["id"].as_str().unwrap().into())
    }

    fn record(&self, event: &Value, bus: &str) {
        self.recent.add(event["id"].as_str().unwrap_or(""), json!({"bus": bus, "at": iso(now_ms()), "event": event}));
    }

    /// Puts an event on a bus: archives it, then runs every rule that matches.
    fn put(&self, bus: &str, event: &Value, hops: u8) {
        let id = event["id"].as_str().unwrap_or("");
        if self.bus(bus).is_err() {
            return self.recent.delivered(id, bus, None, Some("this event bus does not exist"));
        }
        for a in self.kv.list(ARCHIVE).unwrap_or_default().iter().filter(|a| a["EventSourceArn"] == bus) {
            let fits = a["EventPattern"].as_str().and_then(|p| serde_json::from_str(p).ok()).is_none_or(|p| pattern::matches(&p, event));
            // Replayed events are not archived a second time.
            if fits && event["replay-name"].is_null() {
                let _ = self.db().execute("INSERT INTO archived VALUES(?,?,?)", params![a["Arn"].as_str(), now_ms(), event.to_string()]);
            }
        }
        for r in self.rules(bus).unwrap_or_default() {
            self.offer(&r, event, hops);
        }
    }

    fn offer(&self, r: &Value, event: &Value, hops: u8) {
        let p = r["EventPattern"].as_str().and_then(|p| serde_json::from_str(p).ok());
        if r["State"] != "DISABLED" && p.is_some_and(|p| pattern::matches(&p, event)) {
            self.run(r, event, hops);
        }
    }

    /// An event that another service here sends to a bus.
    pub fn from_service(&self, bus: &str, source: &str, kind: &str, resources: Value, detail: Value) {
        let mut part = bus.split(':').skip(3);
        let (region, account) = (part.next().unwrap_or(""), part.next().unwrap_or(""));
        let event = envelope(source, kind, account, region, now_ms(), resources, detail);
        self.recent.add(event["id"].as_str().unwrap_or(""), json!({"bus": bus, "event": event}));
        self.put(bus, &event, 0);
    }

    fn run(&self, r: &Value, event: &Value, hops: u8) {
        let (id, rule) = (event["id"].as_str().unwrap_or(""), r["Name"].as_str().unwrap_or(""));
        let targets = r["Targets"].as_array().unwrap();
        for t in targets {
            let to = t["Arn"].as_str().unwrap_or("");
            let body = input_for(t, r, event);
            let result = if to.contains(":event-bus/") {
                if hops >= MAX_HOPS { Err("too many buses forward to each other".to_string()) } else {
                    self.recent.delivered(id, to, Some(rule), None);
                    self.put(to, event, hops + 1);
                    continue;
                }
            } else if to.contains(":ecs:") {
                match self.targets.ecs.get() {
                    Some(e) => e.from_event(to, &t["EcsParameters"], &body, &format!("events-rule/{rule}").chars().take(36).collect::<String>()).map_err(|e| e.message),
                    None => Err("ECS has not started yet".into()),
                }
            } else {
                self.targets.send(to, &body, Extra { group: t["SqsParameters"]["MessageGroupId"].as_str(), ..Default::default() })
            };
            self.recent.delivered(id, to, Some(rule), result.as_ref().err().map(String::as_str));
            if let (Err(why), Some(q)) = (result, t["DeadLetterConfig"]["Arn"].as_str().and_then(|a| self.sqs.queue(a).ok())) {
                let text = |v: &str| json!({"DataType": "String", "StringValue": v});
                let about = json!({"RULE_ARN": text(r["Arn"].as_str().unwrap_or("")), "TARGET_ARN": text(to), "ERROR_CODE": text("DELIVERY_FAILED"), "ERROR_MESSAGE": text(&why)});
                let _ = self.sqs.send(&q, Outgoing { body: &event.to_string(), attributes: Some(&about), ..Default::default() });
            }
        }
        if targets.is_empty() {
            self.recent.delivered(id, "nothing: the rule has no targets", Some(rule), None);
        }
    }

    fn describe_archive(&self, a: &Value) -> Result<Value> {
        let (count, bytes): (i64, i64) = self.db().query_row("SELECT COUNT(*), COALESCE(SUM(LENGTH(event)),0) FROM archived WHERE archive=?", [a["Arn"].as_str()], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mut out = pick(a, &["ArchiveName", "EventSourceArn", "Description", "EventPattern", "RetentionDays"]);
        out["ArchiveArn"] = a["Arn"].clone();
        out["State"] = json!("ENABLED");
        out["CreationTime"] = seconds(&a["created"]);
        out["EventCount"] = json!(count);
        out["SizeBytes"] = json!(bytes);
        Ok(out)
    }

    fn replay(&self, input: &Value, arn: String) -> Result<Value> {
        let name = need(input, "ReplayName")?;
        let archive = self.kv.get(ARCHIVE, need(input, "EventSourceArn")?)?.ok_or_else(|| missing("Archive".into()))?;
        let to = need(&input["Destination"], "Arn")?;
        if to != archive["EventSourceArn"] {
            return Err(invalid("Parameter Destination.Arn is not valid. Reason: Cross event bus replay is not permitted."));
        }
        if self.kv.get(REPLAY, &arn)?.is_some() {
            return err(400, "ResourceAlreadyExistsException", format!("Replay {name} already exists."));
        }
        let ms = |k: &str| input[k].as_f64().map(|t| (t * 1000.0) as i64).ok_or_else(|| invalid(format!("Parameter {k} is required.")));
        let (from, until) = (ms("EventStartTime")?, ms("EventEndTime")?);
        if from >= until {
            return Err(invalid("Parameter EventEndTime is not valid. Reason: EventStartTime must be before EventEndTime."));
        }
        let events: Vec<String> = {
            let db = self.db();
            let mut s = db.prepare("SELECT event FROM archived WHERE archive=? AND at>=? AND at<=? ORDER BY at, rowid")?;
            s.query_map(params![archive["Arn"].as_str(), from, until], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
        };
        let only = input["Destination"]["FilterArns"].as_array();
        let rules: Vec<_> = self.rules(to)?.into_iter().filter(|r| only.is_none_or(|o| o.is_empty() || o.contains(&r["Arn"]))).collect();
        let started = now_ms();
        for e in events.iter().filter_map(|e| serde_json::from_str::<Value>(e).ok()) {
            let mut e = e;
            e["replay-name"] = json!(name);
            self.record(&e, to);
            rules.iter().for_each(|r| self.offer(r, &e, 0));
        }
        let mut r = pick(input, &["ReplayName", "Description", "EventSourceArn", "Destination", "EventStartTime", "EventEndTime"]);
        (r["Arn"], r["started"], r["ended"]) = (json!(arn), json!(started), json!(now_ms()));
        self.kv.put(REPLAY, &arn, &r)?;
        Ok(json!({"ReplayArn": arn, "State": "STARTING", "ReplayStartTime": seconds(&r["started"])}))
    }
}

fn envelope(source: &str, kind: &str, account: &str, region: &str, at: i64, resources: Value, detail: Value) -> Value {
    // Event times have whole seconds.
    let time = format!("{}Z", &iso(at)[..19]);
    json!({"version": "0", "id": uuid::Uuid::new_v4().to_string(), "detail-type": kind, "source": source, "account": account, "time": time, "region": region, "resources": resources, "detail": detail})
}

/// Follows a simple path such as `$.detail.items[0].name`.
fn path<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    let mut at = v;
    for part in path.strip_prefix('$')?.split('.').filter(|p| !p.is_empty()) {
        let (name, indexes) = part.split_once('[').map_or((part, ""), |(n, i)| (n, i));
        if !name.is_empty() {
            at = at.get(name)?;
        }
        for i in indexes.split('[').filter(|i| !i.is_empty()) {
            let i = i.trim_end_matches(']');
            at = match i.parse::<usize>() {
                Ok(n) => at.get(n)?,
                Err(_) => at.get(i.trim_matches(['\'', '"']))?,
            };
        }
    }
    Some(at)
}

/// What a target receives.
fn input_for(target: &Value, rule: &Value, event: &Value) -> String {
    if let Some(i) = target["Input"].as_str() {
        return i.into();
    }
    if let Some(p) = target["InputPath"].as_str() {
        return path(event, p).map_or("null".into(), Value::to_string);
    }
    let Some(template) = target["InputTransformer"]["InputTemplate"].as_str() else { return event.to_string() };
    let mut values: Map<String, Value> = target["InputTransformer"]["InputPathsMap"].as_object().into_iter().flatten()
        .filter_map(|(k, p)| Some((k.clone(), path(event, p.as_str()?)?.clone()))).collect();
    values.insert("aws.events.rule-arn".into(), rule["Arn"].clone());
    values.insert("aws.events.rule-name".into(), rule["Name"].clone());
    values.insert("aws.events.event.ingestion-time".into(), json!(iso(now_ms())));
    values.insert("aws.events.event.json".into(), event.clone());
    let mut plain = event.clone();
    plain.as_object_mut().unwrap().remove("detail");
    values.insert("aws.events.event".into(), plain);
    transform(template, &values, target["InputTransformer"]["InputPathsMap"].as_object())
}

/// Fills in `<name>` placeholders. Inside quotes, text goes in as it is; elsewhere it becomes JSON.
fn transform(template: &str, values: &Map<String, Value>, declared: Option<&Map<String, Value>>) -> String {
    let (mut out, mut quoted, mut rest) = (String::new(), false, template);
    while let Some(c) = rest.chars().next() {
        if c == '<' && let Some(end) = rest.find('>') {
            let name = &rest[1..end];
            let v = values.get(name);
            if v.is_some() || declared.is_some_and(|d| d.contains_key(name)) {
                let json = v.map(Value::to_string);
                match (quoted, v) {
                    (true, Some(Value::String(_))) => out.push_str(json.unwrap().trim_start_matches('"').strip_suffix('"').unwrap_or("")),
                    (true, Some(_)) => out.push_str(&json.unwrap().replace('\\', "\\\\").replace('"', "\\\"")),
                    (true, None) => {}
                    (false, _) => out.push_str(&json.unwrap_or("\"\"".into())),
                }
                rest = &rest[end + 1..];
                continue;
            }
        }
        if c == '\\' && let Some(next) = rest.chars().nth(1) {
            out.push(c);
            out.push(next);
            rest = &rest[1 + next.len_utf8()..];
            continue;
        }
        if c == '"' {
            quoted = !quoted;
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

fn describe_bus(b: &Value) -> Value {
    let mut out = pick(b, &["Name", "Arn", "Description", "KmsKeyIdentifier", "DeadLetterConfig", "LogConfig"]);
    if b["created"].as_i64().unwrap_or(0) > 0 {
        out["CreationTime"] = seconds(&b["created"]);
        out["LastModifiedTime"] = seconds(&b["modified"]);
    }
    out
}

fn describe_replay(r: &Value) -> Value {
    let mut out = pick(r, &["ReplayName", "Description", "EventSourceArn", "Destination", "EventStartTime", "EventEndTime"]);
    out["ReplayArn"] = r["Arn"].clone();
    out["State"] = json!("COMPLETED");
    out["ReplayStartTime"] = seconds(&r["started"]);
    out["ReplayEndTime"] = seconds(&r["ended"]);
    out["EventLastReplayedTime"] = seconds(&r["ended"]);
    out
}

fn starts(v: &Value, field: &str, input: &Value) -> bool {
    v[field].as_str().unwrap_or("").starts_with(input["NamePrefix"].as_str().unwrap_or(""))
}

fn page(name: &str, all: Vec<Value>, input: &Value) -> Result<Value> {
    let start = match input["NextToken"].as_str() {
        None => 0,
        Some(t) => t.parse::<usize>().map_err(|_| invalid("Parameter NextToken is not valid."))?,
    };
    let max = input["Limit"].as_u64().unwrap_or(100).clamp(1, 100) as usize;
    let more = start + max < all.len();
    let mut out = json!({name: all.into_iter().skip(start).take(max).collect::<Vec<_>>()});
    if more {
        out["NextToken"] = json!((start + max).to_string());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transformer() {
        let event = envelope("shop", "Order", "1", "r", 0, json!([]), json!({"id": 7, "who": "A \"B\"", "items": [{"n": "x"}], "é": "ü"}));
        let t = |template: &str| input_for(&json!({"InputTransformer": {"InputPathsMap": {"id": "$.detail.id", "who": "$.detail.who", "item": "$.detail.items[0]", "name": "$.detail.items[0].n", "gone": "$.detail.nope", "u": "$.detail.é"}, "InputTemplate": template}}), &json!({"Name": "r1", "Arn": "a"}), &event);
        assert_eq!(t("{\"id\": <id>, \"who\": <who>, \"text\": \"é <who> bought <name>\", \"item\": <item>, \"rule\": <aws.events.rule-name>}"),
            r#"{"id": 7, "who": "A \"B\"", "text": "é A \"B\" bought x", "item": {"n":"x"}, "rule": "r1"}"#);
        assert_eq!(t("\"<u> <gone>! a < b\""), "\"ü ! a < b\"");
        assert!(serde_json::from_str::<Value>(&t("{\"e\": <aws.events.event.json>, \"s\": \"<item>\"}")).is_ok());
    }
}
