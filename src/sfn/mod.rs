//! Step Functions: state machines and their executions, activities, versions and aliases.
use crate::{Scope, awsjson, containers::Containers, error::{AwsError, Result}, kv::Kv, logs::Logs, own::Own, s3::store::Store, targets::Targets, util::now_ms, xray::{self, Trace, Xray}};
use axum::{body::Body, http::{Request, Response}};
use serde_json::{Map, Value, json};
use std::{collections::{HashMap, VecDeque}, sync::{Arc, Mutex, MutexGuard}, time::Duration};
use tokio::sync::{Notify, watch};

mod check;
pub mod intrinsic;
mod items;
mod run;
mod task;
use run::Run;
use task::{Waiters, Word};

const MACHINE: &str = "sfn-machine";
const EXECUTION: &str = "sfn-execution";
const HISTORY: &str = "sfn-history";
const ACTIVITY: &str = "sfn-activity";
const MAP: &str = "sfn-map";

/// Why a state or an execution failed.
#[derive(Debug, Clone, PartialEq)]
pub struct Fail {
    pub error: String,
    pub cause: String,
}
impl Fail {
    pub fn new(error: impl Into<String>, cause: impl Into<String>) -> Fail {
        Fail { error: error.into(), cause: cause.into() }
    }
    /// A mistake in the definition or the data, which cannot be retried or caught.
    pub fn runtime(cause: impl Into<String>) -> Fail {
        Fail::new("States.Runtime", cause)
    }
}

pub struct Sfn {
    pub kv: Arc<Kv>,
    pub logs: Arc<Logs>,
    pub xray: Arc<Xray>,
    pub own: Arc<Own>,
    pub targets: Arc<Targets>,
    pub s3: Arc<Store>,
    pub tokens: Waiters,
    containers: Arc<Containers>,
    running: Mutex<HashMap<String, Arc<Run>>>,
    /// Work that activities have not picked up yet: a token and its input.
    offers: Mutex<HashMap<String, VecDeque<(String, String)>>>,
    offered: Notify,
    lock: Mutex<()>,
}

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
fn error(code: &'static str, m: impl Into<String>) -> AwsError {
    AwsError::new(400, code, m)
}
fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
fn need<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().filter(|s| !s.is_empty()).ok_or_else(|| error("ValidationException", format!("1 validation error detected: Value at '{k}' failed to satisfy constraint: Member must not be null")))
}
fn seconds() -> Value {
    json!(now_ms() as f64 / 1000.0)
}
/// Without our own fields, which start with a capital letter, and without empty ones.
pub fn public(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() { o.retain(|k, v| !k.starts_with(char::is_uppercase) && !v.is_null()) }
    v
}
fn only(v: &Value, keys: &[&str]) -> Value {
    keys.iter().filter(|k| !v[**k].is_null()).map(|k| (k.to_string(), v[*k].clone())).collect::<Map<_, _>>().into()
}
fn page(all: Vec<Value>, input: &Value, key: &str, default: usize) -> Value {
    let from = input["nextToken"].as_str().and_then(|t| t.parse().ok()).unwrap_or(0usize);
    let size = input["maxResults"].as_u64().filter(|n| *n > 0).map_or(default, |n| n as usize).min(1000);
    let total = all.len();
    let mut out = json!({key: all.into_iter().skip(from).take(size).collect::<Vec<_>>()});
    if from + size < total { out["nextToken"] = json!((from + size).to_string()) }
    out
}
fn good_name(n: &str) -> Result<()> {
    if n.is_empty() || n.chars().count() > 80 || n.chars().any(|c| c.is_whitespace() || c.is_control() || "<>{}[]?*\"#%\\^|~`$&,;:/".contains(c)) { return Err(error("InvalidName", format!("Invalid Name: '{n}'"))) }
    Ok(())
}

impl Sfn {
    #[allow(clippy::too_many_arguments)]
    pub fn new(kv: Arc<Kv>, logs: Arc<Logs>, xray: Arc<Xray>, own: Arc<Own>, targets: Arc<Targets>, s3: Arc<Store>, containers: Arc<Containers>) -> Result<Arc<Sfn>> {
        // Whatever was running when the emulator stopped cannot go on by itself. It can be redriven.
        for mut e in kv.list(EXECUTION)? {
            if e["status"] == "RUNNING" {
                (e["status"], e["stopDate"], e["cause"]) = (json!("ABORTED"), seconds(), json!("The emulator was restarted"));
                kv.put(EXECUTION, text(&e, "executionArn"), &e)?;
            }
        }
        for mut m in kv.list(MAP)? { if m["status"] == "RUNNING" { m["status"] = json!("ABORTED"); kv.put(MAP, text(&m, "mapRunArn"), &m)? } }
        Ok(Arc::new(Sfn { kv, logs, xray, own, targets, s3, containers, tokens: Mutex::default(), running: Mutex::default(), offers: Mutex::default(), offered: Notify::new(), lock: Mutex::default() }))
    }

    /// Forgets old executions, so that busy workflows do not fill the disk.
    pub async fn watch(self: Arc<Self>) {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let _ = tokio::task::block_in_place(|| -> Result<()> {
                let mut all = self.kv.list(EXECUTION)?;
                all.sort_by(|a, b| b["startDate"].as_f64().partial_cmp(&a["startDate"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
                let mut seen: HashMap<String, usize> = HashMap::new();
                for e in all.iter().filter(|e| e["status"] != "RUNNING") {
                    let n = seen.entry(text(e, "stateMachineArn").into()).or_default();
                    *n += 1;
                    if *n > 1000 { for k in [EXECUTION, HISTORY] { self.kv.delete(k, text(e, "executionArn"))? } }
                }
                Ok(())
            });
        }
    }

    pub async fn handle(self: &Arc<Self>, req: Request<Body>, scope: &Scope) -> Response<Body> {
        let go = async {
            let trace = req.headers().get("x-amzn-trace-id").and_then(|h| h.to_str().ok()).map(String::from);
            let (op, mut input) = awsjson::read(req, 2 << 20).await?;
            if input["traceHeader"].is_null() && trace.is_some() { input["traceHeader"] = json!(trace) }
            self.call(&op, &input, scope).await
        };
        go.await.map_or_else(|e: AwsError| e.json_response(), |v| awsjson::reply(&v))
    }

    // ---- executions ----

    /// Finds a state machine by its ARN, which can also name a version or an alias.
    fn machine(&self, arn: &str) -> Result<Value> {
        let missing = || error("StateMachineDoesNotExist", format!("State Machine Does Not Exist: '{arn}'"));
        let p: Vec<&str> = arn.split(':').collect();
        if p.len() < 7 || p[5] != "stateMachine" { return Err(error("InvalidArn", format!("Invalid Arn: 'Resource type not valid in this context: {arn}'"))) }
        let base = p[..7].join(":");
        let mut m = self.kv.get(MACHINE, &base)?.ok_or_else(missing)?;
        let Some(q) = p.get(7) else { return Ok(m) };
        let mut version = q.to_string();
        if q.parse::<u64>().is_err() {
            let a = m["Aliases"][*q].clone();
            let routes = a["routingConfiguration"].as_array().ok_or_else(missing)?;
            let mut at = uuid::Uuid::new_v4().as_u128() as u64 % 100;
            let route = routes.iter().find(|r| { let w = r["weight"].as_u64().unwrap_or(0); if at < w { true } else { at -= w; false } }).unwrap_or(&routes[0]);
            version = text(route, "stateMachineVersionArn").rsplit(':').next().unwrap_or("").into();
            m["Alias"] = json!(arn);
        }
        let v = m["Versions"].as_array().into_iter().flatten().find(|v| v["Number"].to_string() == version).cloned().ok_or_else(missing)?;
        for k in ["definition", "roleArn", "revisionId", "description"] { m[k] = v[k].clone() }
        m["Version"] = json!(format!("{base}:{version}"));
        Ok(m)
    }

    fn prepare(self: &Arc<Self>, machine: Value, arn: String, input: Value, trace: Option<&str>) -> Run {
        let place: Vec<&str> = arn.split(':').collect();
        let (region, account) = (place.get(3).unwrap_or(&"").to_string(), place.get(4).unwrap_or(&"").to_string());
        let traced = (machine["tracingConfiguration"]["enabled"] == true).then(|| Trace::read(trace, true)).filter(|t| t.sampled).map(|t| (t, xray::new_id()));
        Run { sfn: self.clone(), arn, region, account, express: machine["type"] == "EXPRESS", machine, started: now_ms(), input, redrives: 0, history: Mutex::default(), stop: watch::channel(None).0, ended: watch::channel(None).0, trace: traced, parts: Mutex::default(), saved: Mutex::new(0), look: None, mock: None, context: None, map_run: None }
    }

    fn launch(self: &Arc<Self>, run: Run, from: Option<Value>) -> Arc<Run> {
        let run = Arc::new(run);
        lock(&self.running).insert(run.arn.clone(), run.clone());
        self.save(&run, "RUNNING", None, None);
        tokio::spawn(run.clone().go(from));
        run
    }

    fn start(self: &Arc<Self>, input: &Value) -> Result<Arc<Run>> {
        let mut m = self.machine(need(input, "stateMachineArn")?)?;
        let body = input["input"].as_str().unwrap_or("{}");
        if body.len() > 256 * 1024 { return Err(error("InvalidExecutionInput", "The input is larger than 262144 bytes")) }
        let data: Value = serde_json::from_str(body).map_err(|e| error("InvalidExecutionInput", format!("Invalid State Machine Execution Input: '{e}'")))?;
        let name = input["name"].as_str().map_or_else(|| uuid::Uuid::new_v4().to_string(), String::from);
        good_name(&name)?;
        let base = text(&m, "stateMachineArn").to_string();
        let express = m["type"] == "EXPRESS";
        let arn = if express { format!("{}:{name}:{}", base.replace(":stateMachine:", ":express:"), uuid::Uuid::new_v4()) } else { format!("{}:{name}", base.replace(":stateMachine:", ":execution:")) };
        let _guard = lock(&self.lock);
        if let Some(old) = self.kv.get(EXECUTION, &arn)? {
            if old["status"] == "RUNNING" && old["input"] == data.to_string() && let Some(r) = lock(&self.running).get(&arn) { return Ok(r.clone()) }
            return Err(error("ExecutionAlreadyExists", format!("Execution Already Exists: '{arn}'")));
        }
        m["Parsed"] = serde_json::from_str(text(&m, "definition")).unwrap_or_default();
        Ok(self.launch(self.prepare(m, arn, data, input["traceHeader"].as_str()), None))
    }

    /// Starts an execution for another service here, such as an EventBridge rule.
    pub fn from_event(self: &Arc<Self>, arn: &str, input: &str) -> std::result::Result<(), String> {
        self.start(&json!({"stateMachineArn": arn, "input": input})).map(drop).map_err(|e| e.message)
    }
    pub fn exists(&self, arn: &str) -> bool {
        self.machine(arn).is_ok()
    }

    /// Starts one execution of a distributed map.
    pub fn child(self: &Arc<Self>, parent: &Run, machine: Value, arn: &str, input: Value, express: bool, map: &str) -> Arc<Run> {
        let mut r = self.prepare(machine, arn.into(), input, None);
        (r.express, r.map_run) = (express, Some(map.into()));
        r.trace = parent.trace.as_ref().map(|(t, id)| (Trace { parent: Some(id.clone()), ..t.clone() }, xray::new_id()));
        self.launch(r, None)
    }
    /// Waits for an execution to end, and gives its record.
    pub async fn follow(&self, r: &Arc<Run>) -> Value {
        let mut ended = r.ended.subscribe();
        ended.wait_for(Option::is_some).await.ok().and_then(|v| v.clone()).unwrap_or_default()
    }

    fn save(&self, r: &Run, status: &str, output: Option<Value>, why: Option<Fail>) -> Value {
        let old = self.kv.get(EXECUTION, &r.arn).ok().flatten().unwrap_or_default();
        let mut machine = r.machine.clone();
        machine["Parsed"] = Value::Null;
        // The part of a distributed map is a machine of its own.
        if r.map_run.is_some() { machine["definition"] = json!(r.machine["Parsed"].to_string()) }
        for k in ["Versions", "Aliases", "Tags"] { machine[k] = Value::Null }
        let mut e = json!({"executionArn": r.arn, "stateMachineArn": r.machine["stateMachineArn"], "stateMachineVersionArn": r.machine["Version"], "stateMachineAliasArn": r.machine["Alias"], "name": r.arn.split(':').nth(7).or(r.arn.rsplit(':').next()), "status": status, "startDate": r.started as f64 / 1000.0,
            "input": r.input.to_string(), "inputDetails": {"included": true}, "mapRunArn": r.map_run, "redriveCount": r.redrives, "redriveDate": old["redriveDate"], "Express": r.express, "Machine": machine, "At": old["At"]});
        if let Some((t, _)) = &r.trace { e["traceHeader"] = json!(format!("Root={};Sampled=1", t.root)) }
        if status != "RUNNING" { e["stopDate"] = seconds() }
        if let Some(o) = output { e["output"] = json!(o.to_string()); e["outputDetails"] = json!({"included": true}); }
        if let Some(f) = why {
            if !f.error.is_empty() { e["error"] = json!(f.error) }
            if !f.cause.is_empty() { e["cause"] = json!(f.cause) }
        }
        if let Err(e) = self.kv.put(EXECUTION, &r.arn, &e) { println!("states could not save an execution: {}", e.message) }
        e
    }

    /// An execution started or ended.
    pub fn changed(&self, r: &Run, status: &'static str, output: Option<Value>, why: Option<Fail>) {
        if self.containers.closing.load(std::sync::atomic::Ordering::Relaxed) { return }
        let e = self.save(r, status, output, why);
        if status != "RUNNING" {
            let _ = self.kv.put(HISTORY, &r.arn, &json!(*lock(&r.history)));
            lock(&self.running).remove(&r.arn);
            r.ended.send_replace(Some(e.clone()));
        }
        if let Some(events) = self.targets.events.get().filter(|_| !r.express) {
            let mut d = json!({"output": null, "stopDate": null, "error": null, "cause": null});
            for (k, v) in public(e).as_object().unwrap() { if k != "Machine" { d[k] = v.clone() } }
            for k in ["startDate", "stopDate"] { if let Some(s) = d[k].as_f64() { d[k] = json!((s * 1000.0) as i64) } }
            events.from_service(&format!("arn:aws:events:{}:{}:event-bus/default", r.region, r.account), "aws.states", "Step Functions Execution Status Change", json!([r.arn]), d);
        }
    }

    /// Remembers where an execution is, so that it can be redriven.
    pub fn checkpoint(&self, r: &Run, state: &str, input: &Value, vars: &Map<String, Value>) {
        if r.express || r.look.is_some() { return }
        if let Ok(Some(mut e)) = self.kv.get(EXECUTION, &r.arn) {
            e["At"] = json!({"state": state, "input": input, "vars": vars});
            let _ = self.kv.put(EXECUTION, &r.arn, &e);
        }
        let mut saved = lock(&r.saved);
        if now_ms() - *saved > 2000 {
            *saved = now_ms();
            let _ = self.kv.put(HISTORY, &r.arn, &json!(*lock(&r.history)));
        }
    }
    pub fn save_map(&self, m: &Value) {
        let _ = self.kv.put(MAP, text(m, "mapRunArn"), m);
    }

    /// Gives work to an activity.
    pub fn offer(&self, arn: &str, token: &str, input: &Value) -> std::result::Result<(), Fail> {
        if !self.kv.get(ACTIVITY, arn).is_ok_and(|a| a.is_some()) { return Err(Fail::runtime(format!("Activity Does Not Exist: '{arn}'"))) }
        lock(&self.offers).entry(arn.into()).or_default().push_back((token.into(), input.to_string()));
        self.offered.notify_waiters();
        Ok(())
    }

    /// Everything the web interface shows about executions, Express ones included.
    pub fn overview(&self, machine: &str) -> Result<Value> {
        let mut all: Vec<Value> = self.kv.list(EXECUTION)?.into_iter().filter(|e| e["stateMachineArn"] == machine).map(|e| only(&e, &["executionArn", "name", "status", "startDate", "stopDate", "error"])).collect();
        all.sort_by(|a, b| b["startDate"].as_f64().partial_cmp(&a["startDate"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
        all.truncate(100);
        Ok(json!(all))
    }
    pub fn detail(&self, arn: &str) -> Result<Value> {
        let e = self.kv.get(EXECUTION, arn)?.ok_or_else(|| error("ExecutionDoesNotExist", "This execution no longer exists"))?;
        let definition = e["Machine"]["definition"].clone();
        let mut v = public(e);
        (v["definition"], v["events"]) = (definition, json!(self.events(arn)?));
        Ok(v)
    }
    fn events(&self, arn: &str) -> Result<Vec<Value>> {
        if let Some(r) = lock(&self.running).get(arn) { return Ok(lock(&r.history).clone()) }
        Ok(self.kv.get(HISTORY, arn)?.and_then(|h| h.as_array().cloned()).unwrap_or_default())
    }

    // ---- the API ----

    fn checked(definition: &str, express: bool) -> Result<()> {
        let (_, found) = check::check(definition, express);
        if found.is_empty() { return Ok(()) }
        // Say plainly when the definition is fine but this emulator is not there yet.
        if found.iter().all(|f| f["code"] == "NOT_IMPLEMENTED") { return Err(AwsError::new(501, "NotImplemented", check::summary(&found))) }
        Err(error("InvalidDefinition", format!("Invalid State Machine Definition: '{}'", check::summary(&found))))
    }

    fn publish(m: &mut Value, about: &Value) -> Value {
        let base = text(m, "stateMachineArn").to_string();
        if let Some(last) = m["Versions"].as_array().and_then(|v| v.last()).filter(|v| v["revisionId"] == m["revisionId"]) {
            return json!({"creationDate": last["creationDate"], "stateMachineVersionArn": format!("{base}:{}", last["Number"])});
        }
        let n = m["NextVersion"].as_i64().unwrap_or(1);
        let v = json!({"Number": n, "definition": m["definition"], "roleArn": m["roleArn"], "revisionId": m["revisionId"], "description": about, "creationDate": seconds()});
        if !m["Versions"].is_array() { m["Versions"] = json!([]) }
        m["Versions"].as_array_mut().unwrap().push(v.clone());
        m["NextVersion"] = json!(n + 1);
        json!({"creationDate": v["creationDate"], "stateMachineVersionArn": format!("{base}:{n}")})
    }

    pub async fn call(self: &Arc<Self>, op: &str, input: &Value, scope: &Scope) -> Result<Value> {
        let place = format!("arn:aws:states:{}:{}:", scope.region, scope.account());
        let execution = |k: &str| -> Result<Value> {
            let arn = need(input, k)?;
            if arn.contains(":express:") { return Err(error("InvalidArn", format!("Invalid Arn: 'Resource type not valid in this context: express'. Express executions are shown in the logs and the web interface: {arn}"))) }
            self.kv.get(EXECUTION, arn)?.ok_or_else(|| error("ExecutionDoesNotExist", format!("Execution Does Not Exist: '{arn}'")))
        };
        let base = |arn: &str| arn.split(':').take(7).collect::<Vec<_>>().join(":");
        if input["encryptionConfiguration"]["type"].as_str().is_some_and(|t| t != "AWS_OWNED_KEY") { return Err(AwsError::not_implemented("Encrypting workflows with your own key")) }
        match op {
            "CreateStateMachine" => {
                let (name, definition, role) = (need(input, "name")?, need(input, "definition")?, need(input, "roleArn")?);
                good_name(name)?;
                let kind = input["type"].as_str().unwrap_or("STANDARD");
                Self::checked(definition, kind == "EXPRESS")?;
                let _guard = lock(&self.lock);
                let arn = format!("{place}stateMachine:{name}");
                if let Some(old) = self.kv.get(MACHINE, &arn)? {
                    let same = old["definition"] == definition && old["roleArn"] == role && old["type"] == kind;
                    if !same { return Err(error("StateMachineAlreadyExists", format!("State Machine Already Exists: '{arn}'"))) }
                    return Ok(only(&old, &["stateMachineArn", "creationDate"]));
                }
                let mut m = json!({"stateMachineArn": arn, "name": name, "status": "ACTIVE", "definition": definition, "roleArn": role, "type": kind, "creationDate": seconds(), "revisionId": uuid::Uuid::new_v4().to_string(),
                    "loggingConfiguration": if input["loggingConfiguration"].is_null() { json!({"level": "OFF", "includeExecutionData": false}) } else { input["loggingConfiguration"].clone() },
                    "tracingConfiguration": if input["tracingConfiguration"].is_null() { json!({"enabled": false}) } else { input["tracingConfiguration"].clone() }, "Tags": input["tags"]});
                let mut out = json!({"stateMachineArn": arn, "creationDate": m["creationDate"]});
                if input["publish"] == true { out["stateMachineVersionArn"] = Self::publish(&mut m, &input["versionDescription"])["stateMachineVersionArn"].clone() }
                self.kv.put(MACHINE, &arn, &m)?;
                Ok(out)
            }
            "UpdateStateMachine" => {
                let arn = need(input, "stateMachineArn")?;
                let _guard = lock(&self.lock);
                let mut m = self.kv.get(MACHINE, arn)?.ok_or_else(|| error("StateMachineDoesNotExist", format!("State Machine Does Not Exist: '{arn}'")))?;
                if let Some(d) = input["definition"].as_str() { Self::checked(d, m["type"] == "EXPRESS")? }
                let fields = ["definition", "roleArn", "loggingConfiguration", "tracingConfiguration"];
                if fields.iter().all(|k| input[*k].is_null()) && input["publish"] != true { return Err(error("MissingRequiredParameter", "Either the definition, the role ARN, the LoggingConfiguration, or the TracingConfiguration must be specified")) }
                for k in fields { if !input[k].is_null() { m[k] = input[k].clone() } }
                if fields.iter().any(|k| !input[*k].is_null()) { m["revisionId"] = json!(uuid::Uuid::new_v4().to_string()) }
                let mut out = json!({"updateDate": seconds(), "revisionId": m["revisionId"]});
                if input["publish"] == true { out["stateMachineVersionArn"] = Self::publish(&mut m, &input["versionDescription"])["stateMachineVersionArn"].clone() }
                self.kv.put(MACHINE, arn, &m)?;
                Ok(out)
            }
            "DescribeStateMachine" => {
                let arn = need(input, "stateMachineArn")?;
                let mut m = self.machine(arn)?;
                m["stateMachineArn"] = json!(arn);
                Ok(public(m))
            }
            "DescribeStateMachineForExecution" => {
                let e = execution("executionArn")?;
                let mut m = only(&e["Machine"], &["stateMachineArn", "name", "definition", "roleArn", "loggingConfiguration", "tracingConfiguration", "revisionId"]);
                (m["updateDate"], m["mapRunArn"]) = (e["startDate"].clone(), e["mapRunArn"].clone());
                Ok(public(m))
            }
            "DeleteStateMachine" => {
                let arn = need(input, "stateMachineArn")?;
                for (_, r) in lock(&self.running).iter().filter(|(_, r)| r.machine["stateMachineArn"] == arn) { r.stop.send_replace(Some(("ABORTED", Fail::new("", "The state machine was deleted")))); }
                self.kv.delete(MACHINE, arn)?;
                Ok(json!({}))
            }
            "ListStateMachines" => {
                let mut all: Vec<Value> = self.kv.list(MACHINE)?.into_iter().filter(|m| text(m, "stateMachineArn").starts_with(&place)).map(|m| only(&m, &["stateMachineArn", "name", "type", "creationDate"])).collect();
                all.sort_by(|a, b| text(a, "name").cmp(text(b, "name")));
                Ok(page(all, input, "stateMachines", 100))
            }
            "ValidateStateMachineDefinition" => {
                let (_, found) = check::check(need(input, "definition")?, input["type"] == "EXPRESS");
                Ok(json!({"result": if found.is_empty() { "OK" } else { "FAIL" }, "diagnostics": found, "truncated": false}))
            }

            "PublishStateMachineVersion" => {
                let arn = need(input, "stateMachineArn")?;
                let _guard = lock(&self.lock);
                let mut m = self.kv.get(MACHINE, arn)?.ok_or_else(|| error("StateMachineDoesNotExist", format!("State Machine Does Not Exist: '{arn}'")))?;
                if input["revisionId"].as_str().is_some_and(|r| m["revisionId"] != r) { return Err(error("ConflictException", "The revision ID does not match the current one")) }
                let out = Self::publish(&mut m, &input["description"]);
                self.kv.put(MACHINE, arn, &m)?;
                Ok(out)
            }
            "ListStateMachineVersions" => {
                let arn = need(input, "stateMachineArn")?;
                let m = self.machine(arn)?;
                Ok(page(m["Versions"].as_array().into_iter().flatten().rev().map(|v| json!({"stateMachineVersionArn": format!("{arn}:{}", v["Number"]), "creationDate": v["creationDate"]})).collect(), input, "stateMachineVersions", 100))
            }
            "DeleteStateMachineVersion" => {
                let arn = need(input, "stateMachineVersionArn")?;
                let _guard = lock(&self.lock);
                if let Some(mut m) = self.kv.get(MACHINE, &base(arn))? {
                    if m["Aliases"].to_string().contains(&format!("\"{arn}\"")) { return Err(error("ConflictException", "An alias still uses this version")) }
                    if let Some(v) = m["Versions"].as_array_mut() { v.retain(|v| format!("{}:{}", base(arn), v["Number"]) != arn) }
                    self.kv.put(MACHINE, &base(arn), &m)?;
                }
                Ok(json!({}))
            }
            "CreateStateMachineAlias" | "UpdateStateMachineAlias" => {
                let new = op.starts_with("Create");
                let routes = &input["routingConfiguration"];
                let (arn, name) = if new { (base(text(&routes[0], "stateMachineVersionArn")), need(input, "name")?.to_string()) } else { let a = need(input, "stateMachineAliasArn")?; (base(a), a.rsplit(':').next().unwrap_or("").into()) };
                let _guard = lock(&self.lock);
                let mut m = self.kv.get(MACHINE, &arn)?.ok_or_else(|| error("StateMachineDoesNotExist", format!("State Machine Does Not Exist: '{arn}'")))?;
                if new { good_name(&name)?; if name.parse::<u64>().is_ok() { return Err(error("InvalidName", "An alias name must not be a number")) } }
                if !routes.is_null() {
                    let r = routes.as_array().filter(|r| (1..=2).contains(&r.len())).ok_or_else(|| error("ValidationException", "An alias routes to one or two versions"))?;
                    if r.iter().map(|r| r["weight"].as_i64().unwrap_or(0)).sum::<i64>() != 100 { return Err(error("ValidationException", "The weights must add up to 100")) }
                    for r in r { if base(text(r, "stateMachineVersionArn")) != arn { return Err(error("ValidationException", "Both versions must be of the same state machine")) } self.machine(text(r, "stateMachineVersionArn")).map_err(|e| error("ResourceNotFound", e.message))?; }
                }
                if !m["Aliases"].is_object() { m["Aliases"] = json!({}) }
                let old = m["Aliases"][&name].clone();
                if new && !old.is_null() && old["routingConfiguration"] != *routes { return Err(error("ConflictException", format!("The alias {name} already exists"))) }
                if !new && old.is_null() { return Err(error("ResourceNotFound", "The alias does not exist")) }
                let now = seconds();
                let pick = |k: &str| if input[k].is_null() { old[k].clone() } else { input[k].clone() };
                let a = json!({"stateMachineAliasArn": format!("{arn}:{name}"), "name": name, "description": pick("description"), "routingConfiguration": pick("routingConfiguration"), "creationDate": if new { now.clone() } else { old["creationDate"].clone() }, "updateDate": now});
                m["Aliases"][&name] = a.clone();
                self.kv.put(MACHINE, &arn, &m)?;
                Ok(if new { only(&a, &["stateMachineAliasArn", "creationDate"]) } else { only(&a, &["updateDate"]) })
            }
            "DescribeStateMachineAlias" | "DeleteStateMachineAlias" => {
                let arn = need(input, "stateMachineAliasArn")?;
                let _guard = lock(&self.lock);
                let mut m = self.kv.get(MACHINE, &base(arn))?.unwrap_or_default();
                let a = m["Aliases"].as_object_mut().and_then(|a| a.shift_remove(arn.rsplit(':').next().unwrap_or(""))).ok_or_else(|| error("ResourceNotFound", "The alias does not exist"))?;
                if op.starts_with("Describe") { return Ok(public(a)) }
                self.kv.put(MACHINE, &base(arn), &m)?;
                Ok(json!({}))
            }
            "ListStateMachineAliases" => {
                let m = self.machine(need(input, "stateMachineArn")?)?;
                Ok(page(m["Aliases"].as_object().into_iter().flatten().map(|(_, a)| only(a, &["stateMachineAliasArn", "creationDate"])).collect(), input, "stateMachineAliases", 100))
            }

            "StartExecution" => { let r = self.start(input)?; Ok(json!({"executionArn": r.arn, "startDate": r.started as f64 / 1000.0})) }
            "StartSyncExecution" => {
                if self.machine(need(input, "stateMachineArn")?)?["type"] != "EXPRESS" { return Err(error("StateMachineTypeNotSupported", "This operation is not supported by this type of state machine")) }
                let r = self.start(input)?;
                let e = self.follow(&r).await;
                let ms = now_ms() - r.started;
                let mut out = only(&e, &["executionArn", "stateMachineArn", "name", "startDate", "stopDate", "status", "error", "cause", "input", "inputDetails", "output", "outputDetails", "traceHeader"]);
                out["billingDetails"] = json!({"billedMemoryUsedInMB": 64, "billedDurationInMilliseconds": (ms / 100 + 1) * 100});
                Ok(out)
            }
            "DescribeExecution" => {
                let mut e = execution("executionArn")?;
                let failed = ["FAILED", "TIMED_OUT", "ABORTED"].contains(&text(&e, "status"));
                e["redriveStatus"] = json!(if e["mapRunArn"].is_string() { "REDRIVABLE_BY_MAP_RUN" } else if failed { "REDRIVABLE" } else { "NOT_REDRIVABLE" });
                if !failed { e["redriveStatusReason"] = json!(format!("Execution is {} and cannot be redriven", text(&e, "status"))) }
                Ok(public(e))
            }
            "ListExecutions" => {
                let of = input["stateMachineArn"].as_str();
                if let Some(arn) = of { if self.machine(arn)?["type"] == "EXPRESS" { return Err(error("StateMachineTypeNotSupported", "This operation is not supported by this type of state machine")) } }
                let mut all = self.kv.list(EXECUTION)?;
                all.retain(|e| of.is_none_or(|m| [&e["stateMachineArn"], &e["stateMachineVersionArn"], &e["stateMachineAliasArn"]].iter().any(|x| **x == m)) && input["mapRunArn"].as_str().is_none_or(|m| e["mapRunArn"] == m) && input["statusFilter"].as_str().is_none_or(|s| e["status"] == s)
                    && input["redriveFilter"].as_str().is_none_or(|f| (e["redriveCount"].as_i64() > Some(0)) == (f == "REDRIVEN")));
                all.sort_by(|a, b| b["startDate"].as_f64().partial_cmp(&a["startDate"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
                let shown = all.iter().map(|e| only(e, &["executionArn", "stateMachineArn", "name", "status", "startDate", "stopDate", "mapRunArn", "stateMachineVersionArn", "stateMachineAliasArn", "redriveCount", "redriveDate"])).collect();
                Ok(page(shown, input, "executions", 100))
            }
            "GetExecutionHistory" => {
                execution("executionArn")?;
                let mut all = self.events(text(input, "executionArn"))?;
                if input["reverseOrder"] == true { all.reverse() }
                if input["includeExecutionData"] == false {
                    for e in &mut all { for (k, d) in e.as_object_mut().unwrap() { if k.ends_with("Details") && let Some(d) = d.as_object_mut() { d.retain(|k, _| !["input", "output", "parameters"].contains(&k.as_str())) } } }
                }
                Ok(page(all, input, "events", 100))
            }
            "StopExecution" => {
                let e = execution("executionArn")?;
                let r = lock(&self.running).get(text(&e, "executionArn")).cloned();
                if let Some(r) = r {
                    r.stop.send_if_modified(|s| { let new = s.is_none(); if new { *s = Some(("ABORTED", Fail::new(text(input, "error"), text(input, "cause")))) } new });
                    self.follow(&r).await;
                }
                Ok(json!({"stopDate": seconds()}))
            }
            "RedriveExecution" => {
                let mut e = execution("executionArn")?;
                if !["FAILED", "TIMED_OUT", "ABORTED"].contains(&text(&e, "status")) || e["mapRunArn"].is_string() { return Err(error("ExecutionNotRedrivable", format!("Execution is {} and cannot be redriven", text(&e, "status")))) }
                e["redriveDate"] = seconds();
                self.kv.put(EXECUTION, text(&e, "executionArn"), &e)?;
                let mut m = e["Machine"].clone();
                m["Parsed"] = serde_json::from_str(text(&m, "definition")).unwrap_or_default();
                let mut r = self.prepare(m, text(&e, "executionArn").into(), serde_json::from_str(text(&e, "input")).unwrap_or_default(), None);
                r.started = (e["startDate"].as_f64().unwrap_or(0.0) * 1000.0) as i64;
                r.redrives = e["redriveCount"].as_i64().unwrap_or(0) + 1;
                r.history = Mutex::new(self.events(&r.arn)?);
                self.launch(r, Some(e["At"].clone()).filter(|a| !a.is_null()));
                Ok(json!({"redriveDate": e["redriveDate"]}))
            }

            "SendTaskSuccess" | "SendTaskFailure" | "SendTaskHeartbeat" => {
                let token = need(input, "taskToken")?;
                let word = match op {
                    "SendTaskHeartbeat" => Word::Beat,
                    "SendTaskFailure" => Word::Done(Err(Fail::new(text(input, "error"), text(input, "cause")))),
                    _ => Word::Done(Ok(serde_json::from_str(need(input, "output")?).map_err(|e| error("InvalidOutput", format!("Invalid Output: '{e}'")))?)),
                };
                let mut tokens = lock(&self.tokens);
                let done = matches!(word, Word::Done(_));
                let sent = tokens.get(token).is_some_and(|t| t.send(word).is_ok());
                if done { tokens.remove(token); }
                if sent { Ok(json!({})) } else { Err(error("TaskTimedOut", "Task Timed Out: 'Provided task does not exist anymore'")) }
            }
            "CreateActivity" => {
                let name = need(input, "name")?;
                good_name(name)?;
                let arn = format!("{place}activity:{name}");
                let a = match self.kv.get(ACTIVITY, &arn)? { Some(a) => a, None => { let a = json!({"activityArn": arn, "name": name, "creationDate": seconds(), "Tags": input["tags"]}); self.kv.put(ACTIVITY, &arn, &a)?; a } };
                Ok(only(&a, &["activityArn", "creationDate"]))
            }
            "DescribeActivity" => { let arn = need(input, "activityArn")?; Ok(public(self.kv.get(ACTIVITY, arn)?.ok_or_else(|| error("ActivityDoesNotExist", format!("Activity Does Not Exist: '{arn}'")))?)) }
            "DeleteActivity" => { self.kv.delete(ACTIVITY, need(input, "activityArn")?)?; Ok(json!({})) }
            "ListActivities" => Ok(page(self.kv.list(ACTIVITY)?.into_iter().filter(|a| text(a, "activityArn").starts_with(&place)).map(public).collect(), input, "activities", 100)),
            "GetActivityTask" => {
                let arn = need(input, "activityArn")?;
                if self.kv.get(ACTIVITY, arn)?.is_none() { return Err(error("ActivityDoesNotExist", format!("Activity Does Not Exist: '{arn}'"))) }
                let until = tokio::time::Instant::now() + Duration::from_secs(60);
                loop {
                    let woken = self.offered.notified();
                    while let Some((token, body)) = { let next = lock(&self.offers).get_mut(arn).and_then(VecDeque::pop_front); next } {
                        // Skip work whose task has ended meanwhile.
                        if lock(&self.tokens).get(&token).is_some_and(|t| t.send(Word::Started(text(input, "workerName").into())).is_ok()) { return Ok(json!({"taskToken": token, "input": body})) }
                    }
                    if tokio::time::timeout_at(until, woken).await.is_err() { return Ok(json!({})) }
                }
            }

            "DescribeMapRun" | "UpdateMapRun" => {
                let arn = need(input, "mapRunArn")?;
                let m = self.kv.get(MAP, arn)?.ok_or_else(|| error("ResourceNotFound", format!("Map Run Does Not Exist: '{arn}'")))?;
                if op == "UpdateMapRun" { return Err(AwsError::not_implemented("Changing a map run while it runs")) }
                Ok(m)
            }
            "ListMapRuns" => {
                let e = execution("executionArn")?;
                Ok(page(self.kv.list(MAP)?.into_iter().filter(|m| m["executionArn"] == e["executionArn"]).map(|m| { let mut v = only(&m, &["executionArn", "mapRunArn", "startDate", "stopDate"]); v["stateMachineArn"] = e["stateMachineArn"].clone(); v }).collect(), input, "mapRuns", 100))
            }

            "TagResource" | "UntagResource" | "ListTagsForResource" => {
                let arn = need(input, "resourceArn")?;
                let kind = if arn.contains(":activity:") { ACTIVITY } else { MACHINE };
                let mut v = self.kv.get(kind, arn)?.ok_or_else(|| error("ResourceNotFound", format!("Resource not found: '{arn}'")))?;
                let mut tags = v["Tags"].as_array().cloned().unwrap_or_default();
                if op == "ListTagsForResource" { return Ok(json!({"tags": tags})) }
                let gone: Vec<&Value> = input["tagKeys"].as_array().into_iter().flatten().chain(input["tags"].as_array().into_iter().flatten().map(|t| &t["key"])).collect();
                tags.retain(|t| !gone.contains(&&t["key"]));
                tags.extend(input["tags"].as_array().cloned().unwrap_or_default());
                v["Tags"] = json!(tags);
                self.kv.put(kind, arn, &v)?;
                Ok(json!({}))
            }
            "TestState" => self.test(input, scope).await,
            _ => Err(AwsError::not_implemented(format!("states:{op}"))),
        }
    }

    async fn test(self: &Arc<Self>, input: &Value, scope: &Scope) -> Result<Value> {
        let whole: Value = serde_json::from_str(need(input, "definition")?).map_err(|e| error("InvalidDefinition", format!("Invalid State Machine Definition: '{e}'")))?;
        // With a state name, the definition is a whole state machine.
        fn inside<'a>(v: &'a Value, name: &str) -> Option<&'a Value> {
            if let Some(s) = v["States"].get(name) { return Some(s) }
            v.as_object()?.values().chain(v["Branches"].as_array().into_iter().flatten()).find_map(|x| inside(x, name)).or_else(|| v["States"].as_object()?.values().find_map(|x| inside(x, name)))
        }
        let named = input["stateName"].as_str();
        let s = match named { Some(n) => inside(&whole, n).ok_or_else(|| error("ValidationException", format!("There is no state named '{n}'")))?, None => &whole };
        let ata = s["QueryLanguage"] == "JSONata" || (named.is_some() && whole["QueryLanguage"] == "JSONata");
        let found = check::check_state(s, ata);
        if !found.is_empty() { return Err(error("InvalidDefinition", format!("Invalid State Machine Definition: '{}'", check::summary(&found)))) }
        let read = |k: &str, or: &str| serde_json::from_str::<Value>(input[k].as_str().unwrap_or(or)).map_err(|e| error("InvalidExecutionInput", format!("'{k}' is not valid JSON: {e}")));
        let name = named.unwrap_or("TestState");
        let role = input["roleArn"].clone();
        let mocked = !input["mock"].is_null();
        if matches!(text(s, "Type"), "Map" | "Parallel") && !mocked { return Err(error("ValidationException", format!("A state of type {} needs a 'mock' to be tested", text(s, "Type")))) }
        let machine = json!({"name": "TestState", "stateMachineArn": format!("arn:aws:states:{}:{}:stateMachine:TestState", scope.region, scope.account()), "roleArn": role, "type": "STANDARD"});
        let mut r = self.prepare(machine, format!("arn:aws:states:{}:{}:execution:TestState:{}", scope.region, scope.account(), uuid::Uuid::new_v4()), read("input", "{}")?, None);
        r.look = Some(Mutex::default());
        if mocked { r.mock = Some(input["mock"].clone()) }
        if input["context"].is_string() { r.context = Some(read("context", "{}")?) }
        let vars = read("variables", "{}")?.as_object().cloned().unwrap_or_default();
        let mut out = r.test(name, s, ata, vars, input["stateConfiguration"]["retrierRetryCount"].as_i64().unwrap_or(0)).await;
        let mut look = lock(r.look.as_ref().unwrap()).clone();
        if let Some(d) = look.get_mut("errorDetails") { *d = serde_json::from_str(d.as_str().unwrap_or("{}")).unwrap_or_default() }
        if input["inspectionLevel"].as_str().is_some_and(|l| l != "INFO") { out["inspectionData"] = json!(look) } else if let Some(d) = look.get("errorDetails") { out["inspectionData"] = json!({"errorDetails": d}) }
        Ok(out)
    }
}
