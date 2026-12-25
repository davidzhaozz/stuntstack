//! AgentCore Memory: conversations as events, and what a model learns from them as records.
use super::{invalid, missing, more, reply};
use crate::{Scope, error::{AwsError, Result, err}, kv::Kv, model::Model, own::Own, similar, sns::Sns, util::{now_ms, url_part}};
use axum::{body::Body, http::Response};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::{Arc, Mutex, MutexGuard}, time::{Duration, Instant}};

const MEMORY: &str = "agentcore-memory";
const TYPES: [(&str, &str); 5] = [("semanticMemoryStrategy", "SEMANTIC"), ("summaryMemoryStrategy", "SUMMARIZATION"), ("userPreferenceMemoryStrategy", "USER_PREFERENCE"), ("episodicMemoryStrategy", "EPISODIC"), ("customMemoryStrategy", "CUSTOM")];
/// How long a session must be quiet before a model reads it. AWS takes a minute or so.
const QUIET: Duration = Duration::from_millis(1500);

pub struct Memory {
    kv: Arc<Kv>,
    own: Arc<Own>,
    model: Arc<Model>,
    sns: Arc<Sns>,
    /// Sessions with new messages, and when the last one came.
    waiting: Mutex<HashMap<(String, String, String), Instant>>,
    lock: Mutex<()>,
}

fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
fn events(memory: &str) -> String {
    format!("agentcore-event:{memory}")
}
fn records(memory: &str) -> String {
    format!("agentcore-record:{memory}")
}
fn jobs(memory: &str) -> String {
    format!("agentcore-job:{memory}")
}
fn seconds() -> Value {
    json!(now_ms() as f64 / 1000.0)
}
/// Without our own fields, which start with a capital letter, and without empty ones.
fn public(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() { o.retain(|k, v| !k.starts_with(char::is_uppercase) && !v.is_null()) }
    v
}
fn random(n: usize) -> String {
    uuid::Uuid::new_v4().simple().to_string()[..n].into()
}

/// The strategy as `GetMemory` shows it, from what `CreateMemory` was given.
fn strategy(given: &Value) -> Result<Value> {
    let (field, kind) = TYPES.into_iter().find(|(f, _)| given[*f].is_object()).ok_or_else(|| invalid("A memory strategy needs one of the known types"))?;
    let g = &given[field];
    let name = g["name"].as_str().filter(|n| super::valid_name(n)).ok_or_else(|| invalid("A memory strategy needs a name of letters, numbers and underscores"))?;
    let id = format!("{name}-{}", random(10));
    let custom = &g["configuration"];
    let mut configuration = Value::Null;
    if kind == "CUSTOM" {
        let (what, c) = custom.as_object().and_then(|o| o.iter().find(|(_, v)| !v.is_null())).ok_or_else(|| invalid("A custom strategy needs a configuration"))?;
        configuration = if what == "selfManagedConfiguration" {
            for t in c["triggerConditions"].as_array().into_iter().flatten() { if t.as_object().is_none_or(|t| t.is_empty()) { return Err(invalid("A trigger condition is empty")) } }
            for k in ["topicArn", "payloadDeliveryBucketName"] { if text(&c["invocationConfiguration"], k).is_empty() { return Err(invalid(format!("invocationConfiguration.{k} is required"))) } }
            let mut c = c.clone();
            if c["triggerConditions"].is_null() { c["triggerConditions"] = json!([{"messageBasedTrigger": {"messageCount": 6}}, {"tokenBasedTrigger": {"tokenCount": 5000}}, {"timeBasedTrigger": {"idleSessionTimeout": 20}}]) }
            if c["historicalContextWindowSize"].is_null() { c["historicalContextWindowSize"] = json!(4) }
            json!({"type": "SELF_MANAGED", "selfManagedConfiguration": c})
        } else {
            let (kind, inner) = match what.as_str() { "semanticOverride" => ("SEMANTIC_OVERRIDE", "semantic"), "summaryOverride" => ("SUMMARY_OVERRIDE", "summary"), "userPreferenceOverride" => ("USER_PREFERENCE_OVERRIDE", "userPreference"), _ => ("EPISODIC_OVERRIDE", "episodic") };
            let mut v = json!({"type": kind});
            for step in ["extraction", "consolidation", "reflection"] { if !c[step].is_null() { v[step] = json!({format!("custom{}Configuration", capital(step)): {format!("{inner}{}Override", capital(step)): c[step]}}) } }
            v
        };
    }
    let given_spaces = if g["namespaceTemplates"].is_null() { &g["namespaces"] } else { &g["namespaceTemplates"] };
    let per_session = kind == "SUMMARIZATION" || kind == "EPISODIC" || ["SUMMARY_OVERRIDE", "EPISODIC_OVERRIDE"].contains(&text(&configuration, "type"));
    let spaces = if given_spaces.is_null() { json!([if per_session { "/strategies/{memoryStrategyId}/actors/{actorId}/sessions/{sessionId}/" } else { "/strategies/{memoryStrategyId}/actors/{actorId}/" }]) } else { given_spaces.clone() };
    if (kind == "SUMMARIZATION" || configuration["type"] == "SUMMARY_OVERRIDE") && !spaces.to_string().contains("{sessionId}") { return Err(invalid("The namespace of a summary strategy must contain {sessionId}")) }
    for x in [&g["memoryRecordSchema"], &g["reflectionConfiguration"]["memoryRecordSchema"]] { if !x.is_null() { return Err(AwsError::not_implemented("The memory setting memoryRecordSchema")) } }
    if kind == "EPISODIC" {
        let r = &g["reflectionConfiguration"];
        let r = if r["namespaceTemplates"].is_null() { &r["namespaces"] } else { &r["namespaceTemplates"] };
        let r = if r.is_null() { json!(["/strategies/{memoryStrategyId}/actors/{actorId}/"]) } else { r.clone() };
        configuration = json!({"reflection": {"episodicReflectionConfiguration": {"namespaces": r, "namespaceTemplates": r}}});
    }
    let now = seconds();
    Ok(json!({"strategyId": id, "name": name, "description": g["description"], "configuration": configuration, "type": kind, "namespaces": spaces, "namespaceTemplates": spaces, "createdAt": now, "updatedAt": now, "status": "ACTIVE", "recordExpiryDurationDays": g["recordExpirySpecification"]["recordExpiryDurationDays"]}))
}
fn capital(s: &str) -> String {
    s[..1].to_uppercase() + &s[1..]
}
fn shown(m: Value) -> Value {
    let mut m = public(m);
    for s in m["strategies"].as_array_mut().into_iter().flatten() { *s = public(s.take()) }
    m
}

/// The words of an event's messages, with who said them.
fn messages(e: &Value) -> Vec<(String, String)> {
    e["payload"].as_array().into_iter().flatten().filter_map(|p| {
        if let Some(t) = p["conversational"]["content"]["text"].as_str() { return Some((text(&p["conversational"], "role").to_string(), t.to_string())) }
        (!p["json"]["content"].is_null()).then(|| ("JSON".into(), p["json"]["content"].to_string()))
    }).collect()
}

fn holds(meta: &Value, f: &Value) -> bool {
    let v = &meta[text(&f["left"], "metadataKey")];
    let want = &f["right"]["metadataValue"];
    let plain = |v: &Value| v.as_object().and_then(|o| o.values().find(|v| !v.is_null()).cloned()).unwrap_or_default();
    let (a, b) = (plain(v), plain(want));
    let order = match (a.as_f64(), b.as_f64()) { (Some(a), Some(b)) => a.partial_cmp(&b), _ => a.as_str().zip(b.as_str()).map(|(a, b)| a.cmp(b)) };
    match text(f, "operator") {
        "EXISTS" => !v.is_null(),
        "NOT_EXISTS" => v.is_null(),
        "EQUALS_TO" => !v.is_null() && a == b,
        "CONTAINS" => a.as_array().is_some_and(|a| b.as_array().map_or_else(|| a.contains(&b), |b| b.iter().all(|x| a.contains(x)))) || a.as_str().zip(b.as_str()).is_some_and(|(a, b)| a.contains(b)),
        "BEFORE" | "LESS_THAN" => order.is_some_and(|o| o.is_lt()),
        "AFTER" | "GREATER_THAN" => order.is_some_and(|o| o.is_gt()),
        "LESS_THAN_OR_EQUALS" => order.is_some_and(|o| o.is_le()),
        "GREATER_THAN_OR_EQUALS" => order.is_some_and(|o| o.is_ge()),
        _ => false,
    }
}
fn all_hold(meta: &Value, filters: &Value) -> bool {
    filters.as_array().into_iter().flatten().all(|f| holds(meta, f))
}
/// Whether a record is where the caller looks: in one exact namespace, or anywhere below a path.
fn within(r: &Value, input: &Value) -> Result<bool> {
    let spaces = || r["namespaces"].as_array().into_iter().flatten().filter_map(Value::as_str);
    let day = now_ms() as f64 / 1000.0;
    if r["expiresAt"].as_f64().is_some_and(|t| t <= day) { return Ok(false) }
    if let Some(n) = input["namespace"].as_str() { return Ok(spaces().any(|s| s == n)) }
    let p = input["namespacePath"].as_str().ok_or_else(|| invalid("Either namespace or namespacePath is required"))?.trim_end_matches('/');
    Ok(spaces().any(|s| s.trim_end_matches('/') == p || s.strip_prefix(p).is_some_and(|rest| rest.starts_with('/'))))
}
/// The first JSON value in a model's answer, which often has words around it.
fn json_in(s: &str) -> Option<Value> {
    s.char_indices().filter(|(_, c)| matches!(c, '[' | '{')).find_map(|(i, _)| serde_json::Deserializer::from_str(&s[i..]).into_iter::<Value>().next()?.ok())
}
fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

impl Memory {
    pub fn new(kv: Arc<Kv>, own: Arc<Own>, model: Arc<Model>, sns: Arc<Sns>) -> Arc<Memory> {
        Arc::new(Memory { kv, own, model, sns, waiting: Mutex::default(), lock: Mutex::default() })
    }
    fn waiting(&self) -> MutexGuard<'_, HashMap<(String, String, String), Instant>> {
        self.waiting.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn find(&self, id: &str) -> Result<Value> {
        let id = id.rsplit('/').next().unwrap_or(id);
        self.kv.get(MEMORY, id)?.ok_or_else(|| missing(&format!("Memory {id}")))
    }

    /// Reads sessions that have gone quiet, and forgets what has expired.
    pub async fn watch(self: Arc<Self>) {
        for m in self.kv.list(MEMORY).unwrap_or_default() {
            for e in self.kv.list(&events(text(&m, "id"))).unwrap_or_default() {
                if e["Pending"].as_array().is_some_and(|p| !p.is_empty()) { self.waiting().insert((text(&m, "id").into(), text(&e, "actorId").into(), text(&e, "sessionId").into()), Instant::now()); }
            }
        }
        let mut round = 0u64;
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let due: Vec<_> = self.waiting().iter().filter(|(_, at)| at.elapsed() > QUIET).map(|(k, at)| (k.clone(), *at)).collect();
            for (k, at) in due {
                let done = self.learn(&k, at.elapsed()).await.unwrap_or_else(|e| { println!("agentcore memory: {}", e.message); true });
                // New messages may have come while the model was busy.
                if done { let mut w = self.waiting(); if w.get(&k) == Some(&at) { w.remove(&k); } }
            }
            if round.is_multiple_of(1200) { tokio::task::block_in_place(|| { let _ = self.expire(); }) }
            round += 1;
        }
    }
    fn expire(&self) -> Result<()> {
        let now = now_ms() as f64 / 1000.0;
        for m in self.kv.list(MEMORY)? {
            let (id, days) = (text(&m, "id"), m["eventExpiryDuration"].as_f64().unwrap_or(90.0));
            for e in self.kv.list(&events(id))? { if e["Made"].as_f64().unwrap_or(now) + days * 86400.0 < now { self.kv.delete(&events(id), text(&e, "Key"))? } }
            for r in self.kv.list(&records(id))? { if r["expiresAt"].as_f64().is_some_and(|t| t < now) { self.kv.delete(&records(id), text(&r, "memoryRecordId"))? } }
        }
        Ok(())
    }

    pub async fn route(&self, method: &str, s: &[&str], input: Value, scope: &Scope) -> Result<Response<Body>> {
        match (method, s) {
            ("POST", ["memories", "create"]) => {
                let name = input["name"].as_str().filter(|n| super::valid_name(n)).ok_or_else(|| invalid("name must start with a letter and hold up to 48 letters, numbers and underscores"))?;
                for k in ["streamDeliveryResources", "encryptionKeyArn"] { if !input[k].is_null() { return Err(AwsError::not_implemented(format!("The memory setting {k}"))) } }
                let days = input["eventExpiryDuration"].as_i64().filter(|d| (3..=3650).contains(d)).ok_or_else(|| invalid("eventExpiryDuration must be between 3 and 3650 days"))?;
                let _one = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                let prefix = format!("arn:aws:bedrock-agentcore:{}:{}:memory/", scope.region, scope.account());
                if let Some(old) = self.kv.list(MEMORY)?.into_iter().find(|m| m["name"] == name && text(m, "arn").starts_with(&prefix)) {
                    if !input["clientToken"].is_null() && old["ClientToken"] == input["clientToken"] { return Ok(reply(202, json!({"memory": shown(old)}))) }
                    return err(400, "ValidationException", format!("Memory with name {name} already exists"));
                }
                let strategies = input["memoryStrategies"].as_array().into_iter().flatten().map(strategy).collect::<Result<Vec<_>>>()?;
                let (id, now) = (format!("{name}-{}", random(10)), seconds());
                let mut m = json!({"arn": format!("{prefix}{id}"), "id": id, "name": name, "description": input["description"], "memoryExecutionRoleArn": input["memoryExecutionRoleArn"], "eventExpiryDuration": days, "status": "ACTIVE", "createdAt": now, "updatedAt": now, "strategies": strategies, "indexedKeys": input["indexedKeys"], "namespaceKeys": input["namespaceKeys"], "ClientToken": input["clientToken"]});
                self.kv.put(MEMORY, &id, &m)?;
                super::tag(&self.kv, text(&m, "arn"), &input["tags"])?;
                m["status"] = json!("CREATING");
                Ok(reply(202, json!({"memory": shown(m)})))
            }
            ("POST", ["memories"]) => {
                let prefix = format!("arn:aws:bedrock-agentcore:{}:{}:", scope.region, scope.account());
                let all = self.kv.list(MEMORY)?.into_iter().filter(|m| text(m, "arn").starts_with(&prefix)).map(|m| json!({"arn": m["arn"], "id": m["id"], "status": m["status"], "createdAt": m["createdAt"], "updatedAt": m["updatedAt"]})).collect();
                more("memories", all, &input, 10)
            }
            ("GET", ["memories", id, "details"]) => Ok(reply(200, json!({"memory": shown(self.find(id)?)}))),
            ("PUT", ["memories", id, "update"]) => {
                if !input["streamDeliveryResources"].is_null() { return Err(AwsError::not_implemented("The memory setting streamDeliveryResources")) }
                let _one = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                let mut m = self.find(id)?;
                for k in ["description", "eventExpiryDuration", "memoryExecutionRoleArn", "namespaceKeys"] { if !input[k].is_null() { m[k] = input[k].clone() } }
                if let Some(add) = input["addIndexedKeys"].as_array() { let mut all = m["indexedKeys"].as_array().cloned().unwrap_or_default(); all.extend(add.iter().cloned()); m["indexedKeys"] = json!(all) }
                let c = &input["memoryStrategies"];
                let mut all = m["strategies"].as_array().cloned().unwrap_or_default();
                for d in c["deleteMemoryStrategies"].as_array().into_iter().flatten() { let n = all.len(); all.retain(|s| s["strategyId"] != d["memoryStrategyId"]); if n == all.len() { return Err(missing(&format!("Memory strategy {}", text(d, "memoryStrategyId")))) } }
                for x in c["modifyMemoryStrategies"].as_array().into_iter().flatten() {
                    if !x["memoryRecordSchema"].is_null() { return Err(AwsError::not_implemented("The memory setting memoryRecordSchema")) }
                    let s = all.iter_mut().find(|s| s["strategyId"] == x["memoryStrategyId"]).ok_or_else(|| missing(&format!("Memory strategy {}", text(x, "memoryStrategyId"))))?;
                    if !x["description"].is_null() { s["description"] = x["description"].clone() }
                    let spaces = if x["namespaceTemplates"].is_null() { &x["namespaces"] } else { &x["namespaceTemplates"] };
                    if !spaces.is_null() { (s["namespaces"], s["namespaceTemplates"]) = (spaces.clone(), spaces.clone()) }
                    for (k, v) in x["configuration"].as_object().into_iter().flatten().filter(|(_, v)| !v.is_null()) {
                        if k == "selfManagedConfiguration" { for (k2, v2) in v.as_object().into_iter().flatten() { s["configuration"][k][k2] = v2.clone() } } else { s["configuration"][k] = v.clone() }
                    }
                    if !x["recordExpirySpecification"].is_null() { s["recordExpiryDurationDays"] = x["recordExpirySpecification"]["recordExpiryDurationDays"].clone() }
                    s["updatedAt"] = seconds();
                }
                for a in c["addMemoryStrategies"].as_array().into_iter().flatten() { all.push(strategy(a)?) }
                (m["strategies"], m["updatedAt"]) = (json!(all), seconds());
                self.kv.put(MEMORY, text(&m, "id"), &m)?;
                Ok(reply(202, json!({"memory": shown(m)})))
            }
            ("DELETE", ["memories", id, "delete"]) => {
                let m = self.find(id)?;
                let id = text(&m, "id");
                for k in [events(id), records(id), jobs(id)] { self.kv.clear(&k)? }
                self.kv.delete(MEMORY, id)?;
                self.kv.delete(super::TAGS, text(&m, "arn"))?;
                Ok(reply(202, json!({"memoryId": id, "status": "DELETING"})))
            }
            (_, ["memories", id, rest @ ..]) => {
                let m = self.find(id)?;
                self.data(method, rest, &m, input).await
            }
            _ => Err(AwsError::not_implemented(format!("AgentCore {method} /{}", s.join("/")))),
        }
    }

    async fn data(&self, method: &str, s: &[&str], m: &Value, input: Value) -> Result<Response<Body>> {
        let id = text(m, "id");
        let day = 86400.0;
        match (method, s) {
            ("POST", ["events"]) | ("POST", ["ingest"]) => {
                let ingest = s[0] == "ingest";
                let actor = input["actorId"].as_str().filter(|a| !a.is_empty()).ok_or_else(|| invalid("actorId is required"))?;
                let session = input["sessionId"].as_str().filter(|a| !a.is_empty()).map_or_else(|| uuid::Uuid::new_v4().to_string(), String::from);
                let place = format!("{actor}\u{1f}{session}\u{1f}");
                let payload = if ingest { &input["source"]["inline"]["payload"] } else { &input["payload"] };
                for p in payload.as_array().ok_or_else(|| invalid("payload is required"))? {
                    let c = &p["conversational"];
                    if !c.is_null() && (!["USER", "ASSISTANT", "TOOL", "OTHER"].contains(&text(c, "role")) || !c["content"]["text"].is_string()) { return Err(invalid("A conversational payload needs content.text and a role of USER, ASSISTANT, TOOL or OTHER")) }
                }
                let _one = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                let before = self.kv.under(&events(id), &place)?;
                if let Some(old) = before.iter().find(|e| !input["clientToken"].is_null() && e["ClientToken"] == input["clientToken"]) { return Ok(reply(if ingest { 202 } else { 201 }, if ingest { json!({"sessionId": session}) } else { json!({"event": public(old.clone())}) })) }
                let b = &input["branch"];
                if !b.is_null() {
                    let (name, root) = (text(b, "name"), text(b, "rootEventId"));
                    let known = before.iter().any(|e| e["branch"]["name"] == name);
                    if name.is_empty() || (root.is_empty() && !known && name != "main") { return Err(invalid("A new branch needs a name and a rootEventId")) }
                    if !root.is_empty() && !before.iter().any(|e| e["eventId"] == root) { return Err(invalid(format!("The root event {root} does not exist in this session"))) }
                }
                let declared = m["namespaceKeys"].as_array().cloned().unwrap_or_default();
                for (k, v) in input["extractionConfig"]["namespaceVariables"].as_object().into_iter().flatten() {
                    let d = declared.iter().find(|d| d["key"] == *k).ok_or_else(|| invalid(format!("The namespace variable {k} is not one of the memory's namespaceKeys")))?;
                    let rule = &d["validation"];
                    if rule["allowedValues"].as_array().is_some_and(|a| !a.contains(v)) || rule["regexPattern"].as_str().is_some_and(|p| regex_lite::Regex::new(&format!("^(?:{p})$")).is_ok_and(|r| !r.is_match(v.as_str().unwrap_or("")))) { return Err(invalid(format!("The value of the namespace variable {k} is not allowed"))) }
                }
                let when = [&input["eventTimestamp"], &input["contentTimestamp"]].into_iter().find_map(|t| t.as_f64().or_else(|| t.as_str().and_then(crate::jsonata::read_iso).map(|ms| ms as f64 / 1000.0))).ok_or_else(|| invalid("eventTimestamp is required"))?;
                // Events are ordered by their time, and those of the same moment by when they came.
                let mut order = (when * 1000.0) as i64;
                while before.iter().any(|e| e["Order"] == order) { order += 1 }
                let event = format!("{order:019}#{}", random(8));
                let pending: Vec<&Value> = m["strategies"].as_array().into_iter().flatten().filter(|_| input["extractionMode"] != "SKIP").map(|s| &s["strategyId"]).collect();
                let key = format!("{place}{event}");
                let e = json!({"memoryId": id, "actorId": actor, "sessionId": session, "eventId": event, "eventTimestamp": when, "payload": payload, "branch": b, "metadata": input["metadata"],
                    "Key": key, "Order": order, "Made": seconds(), "Pending": pending, "ClientToken": input["clientToken"], "Variables": input["extractionConfig"]["namespaceVariables"], "Ingest": ingest});
                self.kv.put(&events(id), &key, &e)?;
                if !pending.is_empty() { self.waiting().insert((id.into(), actor.into(), session.clone()), Instant::now()); }
                Ok(if ingest { reply(202, json!({"sessionId": session})) } else { reply(201, json!({"event": public(e)})) })
            }
            (_, ["actor", actor, "sessions", session, "events", event]) => {
                let key = format!("{actor}\u{1f}{session}\u{1f}{event}");
                let e = self.kv.get(&events(id), &key)?.filter(|e| e["Ingest"] != true).ok_or_else(|| missing(&format!("Event {event}")))?;
                if method == "GET" { return Ok(reply(200, json!({"event": public(e)}))) }
                self.kv.delete(&events(id), &key)?;
                Ok(reply(200, json!({"eventId": event})))
            }
            ("POST", ["actor", actor, "sessions", session]) => {
                let all: Vec<Value> = self.kv.under(&events(id), &format!("{actor}\u{1f}{session}\u{1f}"))?.into_iter().filter(|e| e["Ingest"] != true).collect();
                let f = &input["filter"];
                let mut keep = all.clone();
                if let Some(b) = f["branch"]["name"].as_str() {
                    let named = |e: &Value, b: &str| if b == "main" { e["branch"].is_null() || e["branch"]["name"] == "main" } else { e["branch"]["name"] == b };
                    keep = all.iter().filter(|e| named(e, b)).cloned().collect();
                    let mut root = keep.iter().find_map(|e| e["branch"]["rootEventId"].as_str().map(String::from));
                    // Up to where each branch leaves its parent.
                    while let Some(r) = root.take().filter(|_| f["branch"]["includeParentBranches"] == true) {
                        let Some(at) = all.iter().find(|e| e["eventId"] == *r) else { break };
                        let parent = at["branch"]["name"].as_str().unwrap_or("main").to_string();
                        let part: Vec<Value> = all.iter().filter(|e| named(e, &parent) && e["Order"].as_i64() <= at["Order"].as_i64()).cloned().collect();
                        root = part.iter().find_map(|e| e["branch"]["rootEventId"].as_str().map(String::from));
                        keep.extend(part);
                    }
                }
                keep.retain(|e| all_hold(&e["metadata"], &f["eventMetadata"]));
                keep.sort_by_key(|e| std::cmp::Reverse(e["Order"].as_i64()));
                let show = keep.into_iter().map(|e| { let mut e = public(e); if input["includePayloads"] == false { e["payload"] = json!([]) } e }).collect();
                more("events", show, &input, 20)
            }
            ("POST", ["actors"]) => {
                let mut names: Vec<Value> = self.kv.list(&events(id))?.into_iter().filter(|e| e["Ingest"] != true).map(|e| json!({"actorId": e["actorId"]})).collect();
                names.dedup();
                more("actorSummaries", names, &input, 20)
            }
            ("POST", ["actor", actor, "sessions"]) => {
                let mut out: Vec<Value> = vec![];
                for e in self.kv.under(&events(id), &format!("{actor}\u{1f}"))? { if e["Ingest"] != true && out.last().is_none_or(|l| l["sessionId"] != e["sessionId"]) { out.push(json!({"sessionId": e["sessionId"], "actorId": actor, "createdAt": e["Made"]})) } }
                out.sort_by(|a, b| b["createdAt"].as_f64().partial_cmp(&a["createdAt"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
                more("sessionSummaries", out, &input, 20)
            }

            ("POST", ["memoryRecords"]) | ("POST", ["retrieve"]) => {
                let c = if s[0] == "retrieve" { &input["searchCriteria"] } else { &input };
                let mut found = vec![];
                for r in self.kv.list(&records(id))? { if within(&r, &input)? && c["memoryStrategyId"].as_str().is_none_or(|x| r["memoryStrategyId"] == x) && all_hold(&r["metadata"], &c["metadataFilters"]) { found.push(r) } }
                if s[0] == "retrieve" {
                    let query = c["searchQuery"].as_str().filter(|q| !q.is_empty()).ok_or_else(|| invalid("searchCriteria.searchQuery is required"))?;
                    self.rank(id, query, &mut found).await;
                    found.truncate(c["topK"].as_u64().unwrap_or(10).clamp(1, 100) as usize);
                } else { found.sort_by(|a, b| b["createdAt"].as_f64().partial_cmp(&a["createdAt"].as_f64()).unwrap_or(std::cmp::Ordering::Equal)) }
                let show = found.into_iter().map(|r| { let mut r = public(r); r.as_object_mut().unwrap().shift_remove("expiresAt"); r }).collect();
                more("memoryRecordSummaries", show, &input, 20)
            }
            (_, ["memoryRecord" | "memoryRecords", r]) if method == "GET" || method == "DELETE" => {
                let v = self.kv.get(&records(id), r)?.ok_or_else(|| missing(&format!("Memory record {r}")))?;
                if method == "GET" { return Ok(reply(200, json!({"memoryRecord": public(v)}))) }
                self.kv.delete(&records(id), r)?;
                Ok(reply(200, json!({"memoryRecordId": r})))
            }
            ("POST", ["memoryRecords", how @ ("batchCreate" | "batchUpdate" | "batchDelete")]) => {
                let (mut good, mut bad) = (vec![], vec![]);
                let list = input["records"].as_array().filter(|l| l.len() <= 100).ok_or_else(|| invalid("records must hold at most 100 records"))?;
                let life = |x: &Value| input["recordExpirySpecification"]["recordExpiryDurationDays"].as_f64().map(|d| json!(now_ms() as f64 / 1000.0 + d * day)).unwrap_or(x.clone());
                for r in list {
                    if *how == "batchCreate" {
                        let rid = format!("mem-{}", uuid::Uuid::new_v4());
                        if text(&r["content"], "text").is_empty() || r["namespaces"].as_array().is_none_or(|n| n.is_empty()) { bad.push(json!({"memoryRecordId": rid, "status": "FAILED", "requestIdentifier": r["requestIdentifier"], "errorCode": 400, "errorMessage": "A record needs content.text and namespaces"})); continue }
                        self.kv.put(&records(id), &rid, &json!({"memoryRecordId": rid, "content": r["content"], "memoryStrategyId": r["memoryStrategyId"].as_str().unwrap_or(""), "namespaces": r["namespaces"], "createdAt": seconds(), "timestamp": r["timestamp"], "metadata": r["metadata"], "expiresAt": life(&Value::Null)}))?;
                        good.push(json!({"memoryRecordId": rid, "status": "SUCCEEDED", "requestIdentifier": r["requestIdentifier"]}));
                        continue;
                    }
                    let rid = text(r, "memoryRecordId");
                    let Some(mut old) = self.kv.get(&records(id), rid)? else { bad.push(json!({"memoryRecordId": rid, "status": "FAILED", "errorCode": 404, "errorMessage": "The memory record does not exist"})); continue };
                    if *how == "batchDelete" { self.kv.delete(&records(id), rid)? } else {
                        for k in ["content", "namespaces", "memoryStrategyId", "metadata", "timestamp"] { if !r[k].is_null() { old[k] = r[k].clone() } }
                        old["Vector"] = Value::Null;
                        old["expiresAt"] = if input["recordExpirySpecification"]["action"] == "REMOVE" { Value::Null } else { life(&old["expiresAt"]) };
                        self.kv.put(&records(id), rid, &old)?;
                    }
                    good.push(json!({"memoryRecordId": rid, "status": "SUCCEEDED"}));
                }
                Ok(reply(if *how == "batchCreate" { 201 } else { 200 }, json!({"successfulRecords": good, "failedRecords": bad})))
            }

            ("POST", ["extractionJobs"]) => {
                let f = &input["filter"];
                let all = self.kv.list(&jobs(id))?.into_iter().filter(|j| ["strategyId", "sessionId", "actorId", "status"].iter().all(|k| f[*k].is_null() || f[*k] == j[*k])).map(public).collect();
                more("jobs", all, &input, 20)
            }
            ("POST", ["extractionJobs", "start"]) => {
                let j = self.kv.get(&jobs(id), text(&input["extractionJob"], "jobId"))?.ok_or_else(|| missing("The extraction job"))?;
                let place = format!("{}\u{1f}{}\u{1f}", text(&j, "actorId"), text(&j, "sessionId"));
                for x in j["messages"]["messagesList"].as_array().into_iter().flatten() {
                    let key = format!("{place}{}", text(x, "eventId"));
                    if let Some(mut e) = self.kv.get(&events(id), &key)? { let mut p = e["Pending"].as_array().cloned().unwrap_or_default(); if !p.contains(&j["strategyId"]) { p.push(j["strategyId"].clone()) } e["Pending"] = json!(p); self.kv.put(&events(id), &key, &e)?; }
                }
                self.kv.delete(&jobs(id), text(&j, "jobID"))?;
                self.waiting().insert((id.into(), text(&j, "actorId").into(), text(&j, "sessionId").into()), Instant::now());
                Ok(reply(200, json!({"jobId": j["jobID"]})))
            }
            _ => Err(AwsError::not_implemented(format!("AgentCore {method} /memories/…/{}", s.join("/")))),
        }
    }

    /// Puts the records most like the query first, by meaning if Ollama has an embedding model.
    async fn rank(&self, id: &str, query: &str, found: &mut [Value]) {
        let words = |r: &Value| text(&r["content"], "text").to_string();
        let mut score = None;
        if !found.is_empty() && let Some(name) = self.model.embedder().await {
            let new: Vec<usize> = (0..found.len()).filter(|i| found[*i]["Vector"].is_null() || found[*i]["By"] != name).collect();
            let mut ask = vec![query.to_string()];
            ask.extend(new.iter().map(|i| words(&found[*i])));
            if let Some(v) = self.model.embed(&name, &ask).await {
                for (i, v) in new.iter().zip(&v[1..]) { (found[*i]["Vector"], found[*i]["By"]) = (json!(v), json!(name)); let _ = self.kv.put(&records(id), text(&found[*i], "memoryRecordId"), &found[*i]); }
                score = Some(found.iter().map(|r| similar::cosine(&v[0], &r["Vector"].as_array().into_iter().flatten().filter_map(Value::as_f64).collect::<Vec<_>>())).collect::<Vec<_>>());
            }
        }
        let score = score.unwrap_or_else(|| similar::scores(query, &found.iter().map(words).collect::<Vec<_>>()));
        for (r, s) in found.iter_mut().zip(score) { r["score"] = json!(s) }
        found.sort_by(|a, b| b["score"].as_f64().partial_cmp(&a["score"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    }

    // ---- learning from conversations ----

    /// Lets every strategy work on a session's new messages. False if one of them wants to wait.
    async fn learn(&self, key: &(String, String, String), quiet: Duration) -> Result<bool> {
        let (id, actor, session) = key;
        let Some(m) = self.kv.get(MEMORY, id)? else { return Ok(true) };
        let all = self.kv.under(&events(id), &format!("{actor}\u{1f}{session}\u{1f}"))?;
        let mut done = true;
        for s in m["strategies"].as_array().into_iter().flatten() {
            let new: Vec<&Value> = all.iter().filter(|e| e["Pending"].as_array().is_some_and(|p| p.contains(&s["strategyId"]))).collect();
            let said: Vec<(String, String)> = new.iter().flat_map(|e| messages(e)).collect();
            if new.is_empty() { continue }
            let first = new[0]["Order"].as_i64();
            let earlier: Vec<(String, String)> = all.iter().filter(|e| e["Order"].as_i64() < first).flat_map(messages).collect();
            let own = &s["configuration"]["selfManagedConfiguration"];
            let r = if said.is_empty() { Ok(()) } else if own.is_null() { self.extract(&m, s, actor, session, &earlier, &said, new.last().unwrap()).await } else {
                let size = said.iter().map(|m| m.1.len() / 4).sum::<usize>() as u64;
                let due = own["triggerConditions"].as_array().into_iter().flatten().any(|t| t["messageBasedTrigger"]["messageCount"].as_u64().is_some_and(|n| said.len() as u64 >= n) || t["tokenBasedTrigger"]["tokenCount"].as_u64().is_some_and(|n| size >= n) || t["timeBasedTrigger"]["idleSessionTimeout"].as_u64().is_some_and(|n| quiet.as_secs() >= n));
                if !due { done = false; continue }
                self.hand_over(&m, s, own, actor, session, &earlier, &new).await
            };
            if let Err(why) = r {
                println!("agentcore memory could not learn from a session: {why}");
                let job = uuid::Uuid::new_v4().to_string();
                let list: Vec<Value> = new.iter().flat_map(|e| (0..messages(e).len()).map(|i| json!({"eventId": e["eventId"], "messageIndex": i}))).collect();
                self.kv.put(&jobs(id), &job, &json!({"jobID": job, "messages": {"messagesList": list}, "status": "FAILED", "failureReason": why, "strategyId": s["strategyId"], "sessionId": session, "actorId": actor, "At": seconds()}))?;
            }
            for e in &new {
                // Read again: another strategy may have changed it, or the user deleted it.
                let k = text(e, "Key");
                if let Some(mut e) = self.kv.get(&events(id), k)? { if let Some(p) = e["Pending"].as_array_mut() { p.retain(|x| *x != s["strategyId"]) } self.kv.put(&events(id), k, &e)?; }
            }
        }
        Ok(done)
    }

    async fn ask(&self, model: Option<&str>, system: &str, prompt: &str) -> std::result::Result<String, String> {
        let id = model.unwrap_or("global.anthropic.claude-haiku-4-5-20251001-v1:0");
        let body = json!({"system": [{"text": system}], "messages": [{"role": "user", "content": [{"text": prompt}]}], "inferenceConfig": {"temperature": 0.0, "maxTokens": 4096}});
        let r = self.own.request("bedrock", "us-east-1", "agentcore", "POST", &format!("/model/{}/converse", url_part(id)), &[("content-type", "application/json".into())], body.to_string()).await?;
        let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
        if r.status >= 300 { return Err(text(&v, "message").into()) }
        Ok(v["output"]["message"]["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n"))
    }

    #[allow(clippy::too_many_arguments)]
    async fn extract(&self, m: &Value, s: &Value, actor: &str, session: &str, earlier: &[(String, String)], said: &[(String, String)], last: &Value) -> std::result::Result<(), String> {
        let id = text(m, "id");
        let c = &s["configuration"];
        let kind = match text(c, "type") { "SEMANTIC_OVERRIDE" => "SEMANTIC", "SUMMARY_OVERRIDE" => "SUMMARIZATION", "USER_PREFERENCE_OVERRIDE" => "USER_PREFERENCE", "EPISODIC_OVERRIDE" => "EPISODIC", _ => text(s, "type") };
        let over = |step: &str| -> (String, Option<String>) {
            fn deep<'a>(v: &'a Value, k: &str) -> Option<&'a str> { v[k].as_str().or_else(|| v.as_object()?.values().find_map(|x| deep(x, k))) }
            (deep(&c[step], "appendToPrompt").map_or(String::new(), |p| format!("\n\n{p}")), deep(&c[step], "modelId").map(String::from))
        };
        let fill = |t: &Value| -> Vec<String> {
            t.as_array().into_iter().flatten().filter_map(Value::as_str).map(|t| {
                let mut t = t.replace("{memoryStrategyId}", text(s, "strategyId")).replace("{strategyId}", text(s, "strategyId")).replace("{actorId}", actor).replace("{sessionId}", session);
                for (k, v) in last["Variables"].as_object().into_iter().flatten() { t = t.replace(&format!("{{{k}}}"), v.as_str().unwrap_or("")) }
                t
            }).collect()
        };
        let spaces = fill(&s["namespaceTemplates"]);
        let when = last["eventTimestamp"].as_f64().unwrap_or(0.0);
        let day = crate::util::iso((when * 1000.0) as i64)[..10].to_string();
        // Facts and preferences come only from what people and the agent say.
        let wanted = |m: &&(String, String)| !["SEMANTIC", "USER_PREFERENCE"].contains(&kind) || ["USER", "ASSISTANT", "JSON"].contains(&m.0.as_str());
        let write = |l: &[(String, String)], most: usize| { let l: Vec<_> = l.iter().filter(wanted).collect(); l[l.len().saturating_sub(most)..].iter().map(|(r, t)| format!("<{0}>{t}</{0}>", r.to_lowercase())).collect::<Vec<_>>().join("\n") };
        let new = write(said, 200);
        if new.is_empty() { return Ok(()) }
        let talk = format!("<past_conversation>\n{}\n</past_conversation>\n\n<current_conversation date=\"{day}\">\n{new}\n</current_conversation>", write(earlier, 10));
        let mut existing: Vec<Value> = self.kv.list(&records(id)).map_err(|e| e.message)?.into_iter().filter(|r| r["memoryStrategyId"] == s["strategyId"] && r["namespaces"] == json!(spaces)).collect();
        let expires = s["recordExpiryDurationDays"].as_f64().map(|d| now_ms() as f64 / 1000.0 + d * 86400.0);
        let save = |old: Option<&Value>, content: String, spaces: &[String], meta: Value| -> std::result::Result<(), String> {
            let rid = old.map_or_else(|| format!("mem-{}", uuid::Uuid::new_v4()), |o| text(o, "memoryRecordId").into());
            self.kv.put(&records(id), &rid, &json!({"memoryRecordId": rid, "content": {"text": content}, "memoryStrategyId": s["strategyId"], "namespaces": spaces, "createdAt": old.map_or(seconds(), |o| o["createdAt"].clone()), "timestamp": when, "metadata": meta, "expiresAt": expires})).map_err(|e| e.message)
        };

        if kind == "SUMMARIZATION" {
            let (extra, model) = over("consolidation");
            let old = existing.first();
            let system = format!("You keep a running summary of a conversation. Write it as XML: one <topic name=\"...\"> element for each separate subject, holding short factual sentences that name who said or wants what. Keep everything that still matters from the earlier summary, add what is new, and correct what has changed. Answer with the topic elements only, without any other words.{extra}");
            let answer = self.ask(model.as_deref(), &system, &format!("<earlier_summary>\n{}\n</earlier_summary>\n\n{talk}", old.map_or("", |o| text(&o["content"], "text")))).await?;
            let from = answer.find("<topic").ok_or("The model did not answer with a summary")?;
            let to = answer.rfind("</topic>").ok_or("The model did not finish its summary")? + 8;
            return save(old, answer[from..to].trim().into(), &spaces, json!({"x-amz-agentcore-memory-recordType": {"stringValue": "FULL_SESSION"}}));
        }
        if kind == "EPISODIC" {
            let (extra, model) = over("extraction");
            let system = format!("You study a finished piece of work between a user and an assistant, so that the assistant can do better next time. Answer with one JSON object with these text fields: \"situation\" (what was going on), \"intent\" (what the user wanted to achieve), \"assessment\" (\"Yes\", \"No\" or \"Partially\": was it achieved), \"justification\" (why you think so), \"reflection\" (what worked, what did not, and what to do in a similar case). If the conversation holds no task at all, answer {{}}.{extra}");
            let v = json_in(&self.ask(model.as_deref(), &system, &talk).await?).ok_or("The model did not answer with JSON")?;
            if text(&v, "intent").is_empty() { return Ok(()) }
            let tag = |k: &str| format!("  <{k}>{}</{k}>\n", xml(text(&v, k)));
            save(None, format!("<summary>\n{}</summary>", ["situation", "intent", "assessment", "justification", "reflection"].map(tag).concat()), &spaces, Value::Null)?;
            let up = fill(&c["reflection"]["episodicReflectionConfiguration"]["namespaceTemplates"]);
            if up.is_empty() { return Ok(()) }
            let (extra, model) = over("reflection");
            let known: Vec<Value> = self.kv.list(&records(id)).map_err(|e| e.message)?.into_iter().filter(|r| r["memoryStrategyId"] == s["strategyId"] && r["namespaces"] == json!(up) && r["Reflection"] == true).collect();
            let system = format!("You turn experience into general advice for an assistant. From the new episode and the advice so far, write one piece of advice that will help in similar work. Answer with one JSON object: \"id\" (the number of the advice it improves, or null if it is new), \"title\", \"use_cases\" (when it applies), \"hints\" (what to do), \"confidence\" (from 0.1 to 1.0).{extra}");
            let list: String = known.iter().enumerate().map(|(i, r)| format!("{}. {}\n", i + 1, text(&r["content"], "text"))).collect();
            let r = json_in(&self.ask(model.as_deref(), &system, &format!("<advice_so_far>\n{list}</advice_so_far>\n\n<new_episode>\n{v}\n</new_episode>")).await?).ok_or("The model did not answer with JSON")?;
            let old = r["id"].as_u64().and_then(|n| known.get((n as usize).wrapping_sub(1)));
            let rid = old.map_or_else(|| format!("mem-{}", uuid::Uuid::new_v4()), |o| text(o, "memoryRecordId").into());
            let content = json!({"title": r["title"], "use_cases": r["use_cases"], "hints": r["hints"], "confidence": r["confidence"]}).to_string();
            return self.kv.put(&records(id), &rid, &json!({"memoryRecordId": rid, "content": {"text": content}, "memoryStrategyId": s["strategyId"], "namespaces": up, "createdAt": old.map_or(seconds(), |o| o["createdAt"].clone()), "timestamp": when, "expiresAt": expires, "Reflection": true})).map_err(|e| e.message);
        }

        let facts = kind == "SEMANTIC";
        let (extra, model) = over("extraction");
        let system = if facts {
            format!("You find lasting facts in a conversation between a user and an assistant. Each fact must be one complete sentence that makes sense by itself, about the user or what they deal with, using only what was said in <current_conversation>. Replace words such as \"tomorrow\" with the date. Leave out greetings, guesses, and general knowledge. Answer only with a JSON array such as [{{\"fact\": \"The user works as a nurse in Oslo.\"}}], or [] if there is nothing worth keeping.{extra}")
        } else {
            format!("You find what a user likes, dislikes and usually chooses, from a conversation with an assistant. Use only what the user said in <current_conversation>. Leave out one-time requests and anything you would have to guess. Answer only with a JSON array such as [{{\"context\": \"The user said they always sit at the window\", \"preference\": \"Prefers window seats on flights\", \"categories\": [\"travel\"]}}], or [] if there are none.{extra}")
        };
        let answer = json_in(&self.ask(model.as_deref(), &system, &talk).await?).ok_or("The model did not answer with JSON")?;
        let field = if facts { "fact" } else { "preference" };
        let one = |v: &Value| -> Option<String> { let t = v[field].as_str().or(v.as_str()).filter(|t| !t.trim().is_empty())?; Some(if facts { t.trim().into() } else { json!({"context": text(v, "context"), "preference": t.trim(), "categories": if v["categories"].is_array() { v["categories"].clone() } else { json!([]) }}).to_string() }) };
        let list = answer.as_array().cloned().unwrap_or_else(|| answer[format!("{field}s")].as_array().cloned().unwrap_or(vec![answer.clone()]));
        let mut fresh: Vec<String> = list.iter().filter_map(one).filter(|t| !existing.iter().any(|r| text(&r["content"], "text").eq_ignore_ascii_case(t))).collect();
        fresh.dedup();
        if fresh.is_empty() { return Ok(()) }
        // Let the model decide which of the new ones replace something known.
        self.rank(id, &fresh.join("\n"), &mut existing).await;
        existing.truncate(10);
        let mut replaces: HashMap<usize, usize> = HashMap::new();
        let mut skip = vec![];
        if !existing.is_empty() {
            let (extra, model) = over("consolidation");
            let system = format!("You keep a list of memories free of repetition and contradiction. For every new memory decide: \"add\" if it says something the known ones do not, \"update\" if it corrects or extends a known one about the same matter, \"skip\" if a known one already says it. Answer only with a JSON array with one entry for each new memory, such as [{{\"new\": 1, \"operation\": \"update\", \"known\": 2}}, {{\"new\": 2, \"operation\": \"add\"}}].{extra}");
            let number = |l: Vec<&str>| l.iter().enumerate().map(|(i, t)| format!("{}. {t}\n", i + 1)).collect::<String>();
            let v = json_in(&self.ask(model.as_deref(), &system, &format!("<known>\n{}</known>\n\n<new>\n{}</new>", number(existing.iter().map(|r| text(&r["content"], "text")).collect()), number(fresh.iter().map(String::as_str).collect()))).await?).unwrap_or_default();
            for d in v.as_array().into_iter().flatten() {
                let Some(n) = d["new"].as_u64().map(|n| (n as usize).wrapping_sub(1)).filter(|n| *n < fresh.len()) else { continue };
                match (text(d, "operation"), d["known"].as_u64().map(|k| (k as usize).wrapping_sub(1)).filter(|k| *k < existing.len())) { ("update", Some(k)) => { replaces.insert(n, k); } ("skip", _) => skip.push(n), _ => {} }
            }
        }
        for (i, t) in fresh.into_iter().enumerate() { if !skip.contains(&i) { save(replaces.get(&i).map(|k| &existing[*k]), t, &spaces, Value::Null)? } }
        Ok(())
    }

    /// Gives the messages to the user's own code: a file in S3, and a notice through SNS.
    #[allow(clippy::too_many_arguments)]
    async fn hand_over(&self, m: &Value, s: &Value, c: &Value, actor: &str, session: &str, earlier: &[(String, String)], new: &[&Value]) -> std::result::Result<(), String> {
        let arn: Vec<&str> = text(m, "arn").split(':').collect();
        let job = uuid::Uuid::new_v4().to_string();
        let write = |l: Vec<(String, String)>| l.into_iter().map(|(r, t)| json!({"role": r, "content": {"text": t}})).collect::<Vec<_>>();
        let keep = c["historicalContextWindowSize"].as_u64().unwrap_or(4) as usize;
        let body = json!({"jobId": job, "requestId": uuid::Uuid::new_v4().to_string(), "accountId": arn[4], "memoryId": m["id"], "actorId": actor, "sessionId": session, "strategyId": s["strategyId"],
            "startingTimestamp": new[0]["eventTimestamp"], "endingTimestamp": new.last().unwrap()["eventTimestamp"], "currentContext": write(new.iter().flat_map(|e| messages(e)).collect()), "historicalContext": write(earlier[earlier.len().saturating_sub(keep)..].to_vec())});
        let to = &c["invocationConfiguration"];
        let (bucket, key) = (text(to, "payloadDeliveryBucketName"), format!("{}/{}/{job}.json", text(m, "id"), text(s, "strategyId")));
        let r = self.own.request("s3", arn[3], arn[4], "PUT", &format!("/{bucket}/{key}"), &[("content-type", "application/json".into())], body.to_string()).await?;
        if r.status >= 300 { return Err(format!("The payload could not be written to the bucket {bucket}: status {}", r.status)) }
        let note = json!({"jobId": job, "s3PayloadLocation": format!("s3://{bucket}/{key}"), "memoryId": m["id"], "strategyId": s["strategyId"]}).to_string();
        let topic = text(to, "topicArn");
        let mut message = json!({"Message": note});
        if topic.ends_with(".fifo") { (message["MessageGroupId"], message["MessageDeduplicationId"]) = (json!(session), json!(job)) }
        self.sns.publish(topic, &message).map(drop).map_err(|e| format!("The topic {topic} refused the notice: {}", e.message))
    }

    /// What the web interface shows beside what the API tells.
    pub fn overview(&self, id: &str) -> Result<Value> {
        self.find(id)?;
        let mut all = self.kv.list(&records(id))?;
        all.sort_by(|a, b| b["createdAt"].as_f64().partial_cmp(&a["createdAt"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
        all.truncate(500);
        let busy: Vec<Value> = self.waiting().keys().filter(|k| k.0 == id).map(|k| json!({"actor": k.1, "session": k.2})).collect();
        Ok(json!({"records": all.into_iter().map(public).collect::<Vec<_>>(), "waiting": busy, "jobs": self.kv.list(&jobs(id))?.into_iter().map(public).collect::<Vec<_>>()}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn places_filters_and_answers() {
        let r = json!({"namespaces": ["/a/bob/"]});
        let at = |k: &str, v: &str| within(&r, &json!({k: v})).unwrap();
        assert!(at("namespace", "/a/bob/") && !at("namespace", "/a/") && at("namespacePath", "/a/") && at("namespacePath", "/a/bob") && !at("namespacePath", "/a/b"));
        assert!(within(&r, &json!({})).is_err());
        let meta = json!({"n": {"numberValue": 5.0}, "t": {"stringListValue": ["x", "y"]}});
        let f = |k: &str, op: &str, v: Value| holds(&meta, &json!({"left": {"metadataKey": k}, "operator": op, "right": {"metadataValue": v}}));
        assert!(f("n", "GREATER_THAN", json!({"numberValue": 4})) && !f("n", "LESS_THAN", json!({"numberValue": 5})) && f("t", "CONTAINS", json!({"stringValue": "x"})) && f("q", "NOT_EXISTS", json!({})));
        assert_eq!(json_in("Sure! Here: [{\"fact\": \"a\"}] hope it helps"), Some(json!([{"fact": "a"}])));
        assert!(strategy(&json!({"summaryMemoryStrategy": {"name": "s", "namespaces": ["/x"]}})).is_err());
        assert_eq!(strategy(&json!({"semanticMemoryStrategy": {"name": "s"}})).unwrap()["namespaces"][0], "/strategies/{memoryStrategyId}/actors/{actorId}/");
    }
}
