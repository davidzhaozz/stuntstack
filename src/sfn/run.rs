//! Runs one execution of a state machine.
use super::{Fail, Sfn, check::{comparison, expression}, intrinsic::{Sight, short}, lock, task::{How, Kind, Token}};
use crate::{jsonata, jsonpath::Path, util::{iso, now_ms}, xray::{self, Trace}};
use futures_util::{FutureExt, StreamExt, future::BoxFuture, stream::FuturesUnordered};
use serde_json::{Map, Value, json};
use std::{sync::{Arc, Mutex}, time::Duration};

type Vars = Map<String, Value>;
const MOST_EVENTS: usize = 25_000;
const MOST_BYTES: usize = 256 * 1024;

pub struct Run {
    pub sfn: Arc<Sfn>,
    pub arn: String,
    pub machine: Value,
    pub region: String,
    pub account: String,
    pub express: bool,
    pub started: i64,
    pub input: Value,
    pub redrives: i64,
    pub history: Mutex<Vec<Value>>,
    /// Set to end it from outside: a status and a reason.
    pub stop: tokio::sync::watch::Sender<Option<(&'static str, Fail)>>,
    pub ended: tokio::sync::watch::Sender<Option<Value>>,
    pub trace: Option<(Trace, String)>,
    pub map_run: Option<String>,
    pub parts: Mutex<Vec<Value>>,
    pub saved: Mutex<i64>,
    /// For `TestState`: what each step made of the data, and an answer to use instead of the real one.
    pub look: Option<Mutex<Map<String, Value>>>,
    pub mock: Option<Value>,
    pub context: Option<Value>,
}

pub struct Done {
    pub output: Value,
    pub next: Option<String>,
}

/// Where a state is, and what it can see.
struct Here<'a> {
    name: &'a str,
    s: &'a Value,
    ata: bool,
    input: &'a Value,
    vars: &'a Vars,
    context: Value,
}

fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
pub fn covers(list: &Value, error: &str) -> bool {
    list.as_array().into_iter().flatten().filter_map(Value::as_str).any(|e| match e {
        "States.ALL" => !["States.Runtime", "States.DataLimitExceeded"].contains(&error),
        "States.TaskFailed" => !["States.Timeout", "States.HeartbeatTimeout", "States.Runtime", "States.DataLimitExceeded"].contains(&error),
        "States.Timeout" => ["States.Timeout", "States.HeartbeatTimeout"].contains(&error),
        e => e == error,
    })
}

impl Here<'_> {
    fn sight<'b>(&'b self, input: &'b Value) -> Sight<'b> {
        Sight { input, context: &self.context, vars: self.vars }
    }
    /// Evaluates every `{% ... %}` in a value.
    fn fill(&self, v: &Value, field: &str, more: &[(&str, &Value)]) -> Result<Value, Fail> {
        match v {
            Value::String(s) => {
                let Some(e) = expression(s) else { return Ok(v.clone()) };
                let mut names = self.vars.clone();
                let mut states = json!({"input": self.input, "context": self.context});
                for (k, v) in more { states[*k] = (*v).clone() }
                names.insert("states".into(), states);
                match jsonata::eval(e, &names) {
                    Ok(Some(v)) => Ok(v),
                    Ok(None) => Err(Fail::new("States.QueryEvaluationError", format!("The JSONata expression '{}' specified for the field '{field}' returned nothing (undefined).", e.trim()))),
                    Err(p) => Err(Fail::new("States.QueryEvaluationError", format!("The JSONata expression '{}' specified for the field '{field}' threw an error during evaluation. {}: {}", e.trim(), p.code, p.message))),
                }
            }
            Value::Object(o) => Ok(Value::Object(o.iter().map(|(k, v)| Ok((k.clone(), self.fill(v, &format!("{field}/{k}"), more)?))).collect::<Result<_, Fail>>()?)),
            Value::Array(a) => Ok(Value::Array(a.iter().enumerate().map(|(i, v)| self.fill(v, &format!("{field}[{i}]"), more)).collect::<Result<_, _>>()?)),
            v => Ok(v.clone()),
        }
    }
    /// The state's input after `InputPath`.
    fn effective(&self) -> Result<Value, Fail> {
        match &self.s["InputPath"] {
            Value::Null if self.s.as_object().is_some_and(|o| o.contains_key("InputPath")) => Ok(json!({})),
            Value::String(p) => self.sight(self.input).path(p),
            _ => Ok(self.input.clone()),
        }
    }
    /// A whole number given directly, by an expression, or by a path in a field with another name.
    fn count(&self, field: &str, input: &Value) -> Result<Option<f64>, Fail> {
        let v = match (&self.s[field], &self.s[format!("{field}Path")]) {
            (Value::Null, Value::String(p)) => self.sight(input).path(p)?,
            (Value::Null, _) => return Ok(None),
            (v, _) => self.fill(v, field, &[])?,
        };
        v.as_f64().or(v.as_str().and_then(|s| s.parse().ok())).filter(|n| *n >= 0.0).map(Some).ok_or_else(|| Fail::runtime(format!("The value for the field '{field}' must be a number that is not negative, but it was {}", short(&v))))
    }
    fn next(&self) -> Option<String> {
        self.s["Next"].as_str().map(String::from)
    }
}

impl Run {
    /// Records an event and makes it the latest of its branch.
    fn event(&self, kind: &str, prev: &mut i64, details: Option<(&str, Value)>) {
        let mut all = lock(&self.history);
        if all.len() > MOST_EVENTS { return }
        let id = all.len() as i64 + 1;
        let now = now_ms();
        let mut e = json!({"timestamp": now as f64 / 1000.0, "type": kind, "id": id, "previousEventId": *prev});
        if let Some((name, d)) = &details { e[*name] = d.clone(); }
        if self.look.is_none() { self.log(kind, id, *prev, now, details.map(|d| d.1)); }
        all.push(e);
        *prev = id;
    }
    fn log(&self, kind: &str, id: i64, prev: i64, now: i64, details: Option<Value>) {
        let c = &self.machine["loggingConfiguration"];
        let wanted = match text(c, "level") { "ALL" => true, "ERROR" => ["Failed", "TimedOut", "Aborted"].iter().any(|k| kind.ends_with(k)), "FATAL" => ["ExecutionFailed", "ExecutionTimedOut", "ExecutionAborted"].contains(&kind), _ => false };
        let Some(group) = c["destinations"][0]["cloudWatchLogsLogGroup"]["logGroupArn"].as_str().filter(|_| wanted) else { return };
        let mut details = details.unwrap_or(json!({}));
        if c["includeExecutionData"] != true { for k in ["input", "output", "parameters"] { details.as_object_mut().unwrap().shift_remove(k); } }
        let name = group.split(":log-group:").nth(1).unwrap_or("").trim_end_matches(":*");
        let line = json!({"id": id.to_string(), "type": kind, "details": details, "previous_event_id": prev.to_string(), "event_timestamp": now.to_string(), "execution_arn": self.arn, "redrive_count": self.redrives.to_string()});
        self.sfn.logs.write(&self.region, &self.account, name, &format!("states/{}/{}/{:08x}", text(&self.machine, "name"), &iso(self.started)[..16].replace(['T', ':'], "-"), crc(&self.arn)), &[(now, line.to_string())]);
    }
    fn note(&self, k: &str, v: &Value) {
        if let Some(l) = &self.look { lock(l).insert(k.into(), json!(v.as_str().filter(|_| k == "resultText").map_or(v.to_string(), String::from))); }
    }

    /// Runs from start to end and saves how it went.
    pub async fn go(self: Arc<Self>, from: Option<Value>) {
        let mut stop = self.stop.subscribe();
        let mut prev = lock(&self.history).len() as i64;
        if prev == 0 { self.event("ExecutionStarted", &mut prev, Some(("executionStartedEventDetails", json!({"input": self.input.to_string(), "inputDetails": {"included": true}, "roleArn": self.machine["roleArn"]})))) }
        else { self.event("ExecutionRedriven", &mut prev, Some(("executionRedrivenEventDetails", json!({"redriveCount": self.redrives})))) }
        self.sfn.changed(&self, "RUNNING", None, None);
        let def: Value = self.machine["Parsed"].clone();
        let (at, input, vars) = match &from { Some(f) => (text(f, "state").to_string(), f["input"].clone(), f["vars"].as_object().cloned().unwrap_or_default()), None => (text(&def, "StartAt").into(), self.input.clone(), Map::new()) };
        // Express workflows may take five minutes, whatever they say themselves.
        let limit = match (def["TimeoutSeconds"].as_u64(), self.express) { (Some(n), true) => Some(n.min(300)), (None, true) => Some(300), (n, false) => n };
        let mut last = prev;
        let work = self.states(&def, def["QueryLanguage"] == "JSONata", at, input, vars, None, &mut last, true);
        let end = tokio::select! {
            r = work => match r { Ok(v) => ("SUCCEEDED", Some(v), None), Err(f) => ("FAILED", None, Some(f)) },
            () = async { match limit { Some(n) => tokio::time::sleep(Duration::from_secs(n)).await, None => std::future::pending().await } } => ("TIMED_OUT", None, Some(Fail::new("States.Timeout", ""))),
            r = stop.wait_for(Option::is_some) => match r.ok().and_then(|r| r.clone()) { Some((s, f)) => (s, None, Some(f)), None => ("ABORTED", None, None) },
        };
        let mut prev = lock(&self.history).len() as i64;
        let why = end.2.as_ref().map(|f| { let mut v = json!({}); if !f.error.is_empty() { v["error"] = json!(f.error) } if !f.cause.is_empty() { v["cause"] = json!(f.cause) } v });
        match end.0 {
            "SUCCEEDED" => self.event("ExecutionSucceeded", &mut prev, Some(("executionSucceededEventDetails", json!({"output": end.1.as_ref().unwrap().to_string(), "outputDetails": {"included": true}})))),
            "FAILED" => self.event("ExecutionFailed", &mut prev, Some(("executionFailedEventDetails", why.unwrap()))),
            "TIMED_OUT" => self.event("ExecutionTimedOut", &mut prev, Some(("executionTimedOutEventDetails", why.unwrap()))),
            _ => self.event("ExecutionAborted", &mut prev, Some(("executionAbortedEventDetails", why.unwrap_or(json!({}))))),
        }
        if let Some((t, id)) = &self.trace {
            let mut s = json!({"trace_id": t.root, "id": id, "name": self.machine["name"], "start_time": self.started as f64 / 1000.0, "end_time": now_ms() as f64 / 1000.0, "origin": "AWS::StepFunctions::StateMachine", "aws": {"execution_arn": self.arn, "account_id": self.account}, "subsegments": *lock(&self.parts)});
            if let Some(p) = &t.parent { s["parent_id"] = json!(p) }
            if end.0 != "SUCCEEDED" { s["fault"] = json!(true) }
            self.sfn.xray.put(s);
        }
        self.sfn.changed(&self, end.0, end.1, end.2);
    }

    #[allow(clippy::too_many_arguments)]
    fn states<'a>(&'a self, m: &'a Value, ata: bool, start: String, input: Value, vars: Vars, item: Option<Value>, prev: &'a mut i64, top: bool) -> BoxFuture<'a, Result<Value, Fail>> {
        async move {
            let (mut name, mut input, mut vars) = (start, input, vars);
            loop {
                if lock(&self.history).len() >= MOST_EVENTS { return Err(Fail::runtime(format!("The execution reached the maximum number of history events ({MOST_EVENTS})."))) }
                let s = &m["States"][&name];
                if top { self.sfn.checkpoint(self, &name, &input, &vars); }
                let begun = now_ms();
                let part = xray::new_id();
                let r = self.state(&name, s, ata || s["QueryLanguage"] == "JSONata", input, &mut vars, item.as_ref(), prev, &part).await;
                if self.trace.is_some() && !matches!(text(s, "Type"), "Pass" | "Choice" | "Succeed" | "Fail") {
                    let mut p = json!({"id": part, "name": name, "start_time": begun as f64 / 1000.0, "end_time": now_ms() as f64 / 1000.0});
                    if r.is_err() { p["fault"] = json!(true) }
                    lock(&self.parts).push(p);
                }
                let d = r?;
                match d.next { Some(n) => (name, input) = (n, d.output), None => return Ok(d.output) }
            }
        }.boxed()
    }

    /// Runs one state, with its retries and catchers.
    #[allow(clippy::too_many_arguments)]
    async fn state(&self, name: &str, s: &Value, ata: bool, input: Value, vars: &mut Vars, item: Option<&Value>, prev: &mut i64, part: &str) -> Result<Done, Fail> {
        let kind = text(s, "Type");
        let entered = iso(now_ms());
        self.event(&format!("{kind}StateEntered"), prev, Some(("stateEnteredEventDetails", json!({"name": name, "input": input.to_string(), "inputDetails": {"included": true}}))));
        let mut tried = vec![0i64; s["Retry"].as_array().map_or(0, Vec::len)];
        let mut retries = 0;
        let (done, new) = loop {
            let context = self.context(name, &entered, retries, item);
            let here = Here { name, s, ata, input: &input, vars, context };
            let fail = match self.attempt(&here, prev, part).await { Ok(d) => break d, Err(f) => f };
            let retrier = s["Retry"].as_array().into_iter().flatten().enumerate().find(|(_, r)| covers(&r["ErrorEquals"], &fail.error));
            if let Some((i, r)) = retrier && tried[i] < r["MaxAttempts"].as_i64().unwrap_or(3) {
                tokio::time::sleep(Duration::from_secs_f64(pause(r, tried[i], true))).await;
                tried[i] += 1;
                retries += 1;
                continue;
            }
            match self.caught(&here, &fail)? { Some(d) => break d.1, None => return Err(fail) }
        };
        vars.extend(new.clone());
        if done.output.to_string().len() > MOST_BYTES { return Err(Fail::new("States.DataLimitExceeded", format!("The state/task '{name}' returned a result with a size exceeding the maximum number of bytes service limit."))) }
        if kind != "Fail" {
            let mut d = json!({"name": name, "output": done.output.to_string(), "outputDetails": {"included": true}});
            if !new.is_empty() { d["assignedVariables"] = new.iter().map(|(k, v)| (k.clone(), json!(v.to_string()))).collect::<Map<_, _>>().into(); d["assignedVariablesDetails"] = json!({"included": true}); }
            self.event(&format!("{kind}StateExited"), prev, Some(("stateExitedEventDetails", d)));
        }
        Ok(done)
    }

    fn context(&self, name: &str, entered: &str, retries: i64, item: Option<&Value>) -> Value {
        if let Some(c) = &self.context { return c.clone() }
        let mut c = json!({"Execution": {"Id": self.arn, "Input": self.input, "Name": self.arn.rsplit(':').next(), "RoleArn": self.machine["roleArn"], "StartTime": iso(self.started), "RedriveCount": self.redrives},
            "StateMachine": {"Id": self.machine["stateMachineArn"], "Name": self.machine["name"]}, "State": {"Name": name, "EnteredTime": entered, "RetryCount": retries}});
        if let Some(i) = item { c["Map"] = json!({"Item": i}) }
        c
    }

    /// What a catcher makes of an error: which one it is, the output, and new variables.
    fn caught(&self, h: &Here, f: &Fail) -> Result<Option<(usize, (Done, Vars))>, Fail> {
        let Some((i, c)) = h.s["Catch"].as_array().into_iter().flatten().enumerate().find(|(_, c)| covers(&c["ErrorEquals"], &f.error)) else { return Ok(None) };
        let error = json!({"Error": f.error, "Cause": f.cause});
        let next = c["Next"].as_str().map(String::from);
        let (output, new) = if h.ata {
            let more = [("errorOutput", &error)];
            (if c["Output"].is_null() { error.clone() } else { h.fill(&c["Output"], "Catch/Output", &more)? }, h.fill(&c["Assign"], "Catch/Assign", &more)?)
        } else { (place(c, h.input, error.clone())?, h.sight(&error).template(&c["Assign"])?) };
        Ok(Some((i, (Done { output, next }, new.as_object().cloned().unwrap_or_default()))))
    }

    /// One try at a state: the output, where to go next, and new variables.
    async fn attempt(&self, h: &Here<'_>, prev: &mut i64, part: &str) -> Result<(Done, Vars), Fail> {
        let s = h.s;
        self.note("input", h.input);
        let kind = text(s, "Type");
        if kind == "Fail" {
            let say = |k: &str| -> Result<String, Fail> {
                let v = match (&s[k], &s[format!("{k}Path")]) { (Value::Null, Value::String(p)) => h.sight(h.input).value(p)?, (v, _) => h.fill(v, k, &[])? };
                Ok(v.as_str().map_or_else(|| if v.is_null() { String::new() } else { v.to_string() }, String::from))
            };
            return Err(Fail::new(say("Error")?, say("Cause")?));
        }
        let input = if h.ata { h.input.clone() } else { h.effective()? };
        self.note("afterInputPath", &input);

        if kind == "Choice" {
            for c in s["Choices"].as_array().into_iter().flatten() {
                let yes = if h.ata {
                    match h.fill(&c["Condition"], "Choices/Condition", &[])? { Value::Bool(b) => b, v => return Err(Fail::new("States.QueryEvaluationError", format!("The JSONata expression specified for the field 'Condition' must return a boolean, but it returned {}", short(&v)))) }
                } else { rule(c, &h.sight(&input))? };
                if yes { return self.finish(h, c, &input, None, c["Next"].as_str().map(String::from)) }
            }
            let Some(next) = s["Default"].as_str() else { return Err(Fail::new("States.NoChoiceMatched", format!("No choice rule matched, and the state '{}' has no 'Default'", h.name))) };
            return self.finish(h, s, &input, None, Some(next.into()));
        }
        if kind == "Wait" {
            let ms = match (h.count("Seconds", &input)?, &s["TimestampPath"], &s["Timestamp"]) {
                (Some(n), ..) => (n * 1000.0) as i64,
                (_, p, t) => {
                    let v = if let Some(p) = p.as_str() { h.sight(&input).path(p)? } else { h.fill(t, "Timestamp", &[])? };
                    let at = v.as_str().and_then(jsonata::read_iso).ok_or_else(|| Fail::runtime(format!("The value for a wait must be a timestamp such as 2024-08-18T17:33:00Z, but it was {}", short(&v))))?;
                    at - now_ms()
                }
            };
            if self.look.is_none() { tokio::time::sleep(Duration::from_millis(ms.max(0) as u64)).await }
            return self.finish(h, s, &input, None, h.next());
        }
        if kind == "Succeed" { return self.finish(h, s, &input, None, None) }
        if kind == "Pass" {
            let r = if h.ata { None } else if !s["Result"].is_null() { Some(s["Result"].clone()) } else if !s["Parameters"].is_null() { Some(h.sight(&input).template(&s["Parameters"])?) } else { None };
            if !s["Parameters"].is_null() && let Some(r) = &r { self.note("afterParameters", r) }
            let result = r.unwrap_or(input.clone());
            return self.finish(h, s, &input, (!h.ata).then_some(result), h.next());
        }

        let result = match kind {
            "Task" => self.task(h, &input, prev, part).await?,
            "Parallel" => self.parallel(h, &input, prev).await?,
            _ => self.map(h, &input, prev).await?,
        };
        self.note("result", &result);
        if result.to_string().len() > MOST_BYTES { return Err(Fail::new("States.DataLimitExceeded", format!("The state/task '{}' returned a result with a size exceeding the maximum number of bytes service limit.", h.name))) }
        self.finish(h, s, &input, Some(result), h.next())
    }

    /// Turns a result into the state's output and variables. `from` holds the fields that say how.
    fn finish(&self, h: &Here, from: &Value, input: &Value, result: Option<Value>, next: Option<String>) -> Result<(Done, Vars), Fail> {
        // A choice rule can have its own output; without one, the state's applies.
        let output_field = if from["Output"].is_null() { &h.s["Output"] } else { &from["Output"] };
        if h.ata {
            let more: Vec<(&str, &Value)> = result.iter().map(|r| ("result", r)).collect();
            let output = if output_field.is_null() { result.clone().unwrap_or(h.input.clone()) } else { h.fill(output_field, "Output", &more)? };
            let new = h.fill(&from["Assign"], "Assign", &more)?;
            return Ok((Done { output, next }, new.as_object().cloned().unwrap_or_default()));
        }
        let new = h.sight(result.as_ref().unwrap_or(input)).template(&from["Assign"])?.as_object().cloned().unwrap_or_default();
        let whole = match result {
            None => input.clone(),
            Some(r) => {
                let picked = if h.s["ResultSelector"].is_null() { r } else { let v = h.sight(&r).template(&h.s["ResultSelector"])?; self.note("afterResultSelector", &v); v };
                let v = place(h.s, h.input, picked)?;
                self.note("afterResultPath", &v);
                v
            }
        };
        let output = match &h.s["OutputPath"] {
            Value::Null if h.s.as_object().is_some_and(|o| o.contains_key("OutputPath")) => json!({}),
            Value::String(p) => h.sight(&whole).path(p)?,
            _ => whole,
        };
        Ok((Done { output, next }, new))
    }

    async fn task(&self, h: &Here<'_>, input: &Value, prev: &mut i64, part: &str) -> Result<Value, Fail> {
        let resource = text(h.s, "Resource");
        let kind = Kind::read(resource).map_err(Fail::runtime)?;
        let waits = matches!(kind, Kind::Activity(_) | Kind::Call { how: How::Token, .. });
        let mut token = (waits && self.mock.is_none()).then(|| Token::new(&self.sfn));
        let mut with_token = Here { context: h.context.clone(), ..*h };
        if let Some(t) = &token { with_token.context["Task"] = json!({"Token": t.id}) }
        let h = &with_token;
        let params = match (h.ata, &h.s["Arguments"], &h.s["Parameters"]) {
            (true, Value::Null, _) => h.input.clone(),
            (true, a, _) => h.fill(a, "Arguments", &[])?,
            (_, _, Value::Null) => input.clone(),
            (_, _, p) => h.sight(input).template(p)?,
        };
        self.note(if h.ata { "afterArguments" } else { "afterParameters" }, &params);
        let limit = h.count("TimeoutSeconds", input)?;
        let beat = h.count("HeartbeatSeconds", input)?;
        if let Some(m) = &self.mock { return mocked(m) }

        let trace = self.trace.as_ref().map(|(t, _)| t.header(part));
        // Events have their own names for functions, activities and everything else.
        let (group, first, base) = match &kind {
            Kind::Function(_) => ("LambdaFunction", "lambdaFunction", json!({})),
            Kind::Activity(_) => ("Activity", "activity", json!({})),
            Kind::Call { service, action, how, sdk } => ("Task", "task", json!({"resourceType": if *sdk { format!("aws-sdk:{service}") } else { service.to_string() }, "resource": format!("{action}{}", match how { How::Answer => "", How::Sync(2) => ".sync:2", How::Sync(_) => ".sync", How::Token => ".waitForTaskToken" })})),
        };
        let with = |more: Value| { let mut b = base.clone(); b.as_object_mut().unwrap().extend(more.as_object().cloned().unwrap_or_default()); b };
        let mut scheduled = if group == "Task" { with(json!({"region": self.region, "parameters": params.to_string()})) } else { json!({"resource": resource, "input": params.to_string(), "inputDetails": {"included": true}}) };
        if let Some(n) = limit { scheduled["timeoutInSeconds"] = json!(n as i64) }
        if let Some(n) = beat { scheduled["heartbeatInSeconds"] = json!(n as i64) }
        self.event(&format!("{group}Scheduled"), prev, Some((&format!("{first}ScheduledEventDetails"), scheduled)));
        if group != "Activity" { self.event(&format!("{group}Started"), prev, (group == "Task").then(|| ("taskStartedEventDetails", base.clone()))) }

        let beat = beat.map(Duration::from_secs_f64);
        let work = async {
            match kind {
                Kind::Function(arn) => self.sfn.function(arn, params.to_string(), trace).await.map(|r| r.0),
                Kind::Activity(arn) => {
                    let t = token.as_mut().unwrap();
                    self.sfn.offer(arn, &t.id, &params)?;
                    t.answer(beat, |who| self.event("ActivityStarted", prev, Some(("activityStartedEventDetails", json!({"workerName": who}))))).await
                }
                Kind::Call { service, action, how, sdk } => {
                    let r = self.call(service, action, how, sdk, params, trace).await?;
                    if how == How::Answer { return Ok(r) }
                    if let How::Sync(_) = how { return Ok(r) }
                    self.event("TaskSubmitted", prev, Some(("taskSubmittedEventDetails", with(json!({"output": r.to_string(), "outputDetails": {"included": true}})))));
                    token.as_mut().unwrap().answer(beat, |_| {}).await
                }
            }
        };
        let r = match limit { Some(n) => tokio::time::timeout(Duration::from_secs_f64(n), work).await.unwrap_or_else(|_| Err(Fail::new("States.Timeout", ""))), None => work.await };
        match &r {
            Ok(v) => self.event(&format!("{group}Succeeded"), prev, Some((&format!("{first}SucceededEventDetails"), with(json!({"output": v.to_string(), "outputDetails": {"included": true}}))))),
            Err(f) => { let end = if f.error.ends_with("Timeout") && f.error.starts_with("States.") { "TimedOut" } else { "Failed" }; self.event(&format!("{group}{end}"), prev, Some((&format!("{first}{end}EventDetails"), with(json!({"error": f.error, "cause": f.cause}))))) }
        }
        r
    }

    async fn parallel(&self, h: &Here<'_>, input: &Value, prev: &mut i64) -> Result<Value, Fail> {
        let input = match (h.ata, &h.s["Arguments"], &h.s["Parameters"]) { (true, a, _) if !a.is_null() => h.fill(a, "Arguments", &[])?, (false, _, p) if !p.is_null() => h.sight(input).template(p)?, _ => input.clone() };
        if let Some(m) = &self.mock { return mocked(m) }
        self.event("ParallelStateStarted", prev, None);
        let branches = h.s["Branches"].as_array().unwrap();
        let start = *prev;
        let item = h.context["Map"]["Item"].is_object().then(|| h.context["Map"]["Item"].clone());
        let mut going: FuturesUnordered<_> = branches.iter().enumerate().map(|(i, b)| {
            let (input, item) = (input.clone(), item.clone());
            async move {
                let mut mine = start;
                let r = self.states(b, h.ata, text(b, "StartAt").into(), input, h.vars.clone(), item, &mut mine, false).await;
                (i, r, mine)
            }
        }).collect();
        let mut out = vec![Value::Null; branches.len()];
        while let Some((i, r, last)) = going.next().await {
            *prev = last;
            match r { Ok(v) => out[i] = v, Err(f) => { self.event("ParallelStateFailed", prev, None); return Err(f) } }
        }
        self.event("ParallelStateSucceeded", prev, None);
        Ok(json!(out))
    }

    async fn map(&self, h: &Here<'_>, input: &Value, prev: &mut i64) -> Result<Value, Fail> {
        let s = h.s;
        let p = if s["ItemProcessor"].is_null() { &s["Iterator"] } else { &s["ItemProcessor"] };
        let far = p["ProcessorConfig"]["Mode"] == "DISTRIBUTED";
        let items = if let Some(r) = s["ItemReader"].as_object() {
            let r = Value::Object(r.clone());
            let r = if h.ata { h.fill(&r, "ItemReader", &[])? } else { let mut r = r; r["Parameters"] = h.sight(input).template(&r["Parameters"])?; r };
            super::items::read(self, &r)?
        } else {
            let v = match (h.ata, &s["Items"], &s["ItemsPath"]) { (true, i, _) if !i.is_null() => h.fill(i, "Items", &[])?, (false, _, Value::String(p)) => h.sight(input).path(p)?, _ => input.clone() };
            self.note(if h.ata { "afterItemsPointer" } else { "afterItemsPath" }, &v);
            match v {
                Value::Array(a) => a,
                // Objects are gone through as pairs.
                Value::Object(o) if h.ata || far => o.into_iter().map(|(k, v)| json!({"Key": k, "Value": v})).collect(),
                v => return Err(Fail::runtime(format!("The Map state '{}' needs an array, but got {}", h.name, short(&v)))),
            }
        };
        let selector = if s["ItemSelector"].is_null() { &s["Parameters"] } else { &s["ItemSelector"] };
        let most = h.count("MaxConcurrency", input)?.unwrap_or(0.0) as usize;
        let mut chosen = Vec::with_capacity(items.len());
        for (i, v) in items.into_iter().enumerate() {
            let item = json!({"Index": i, "Value": v});
            let picked = if selector.is_null() { v } else {
                let mut one = Here { context: h.context.clone(), ..*h };
                one.context["Map"] = json!({"Item": item});
                if h.ata { one.fill(selector, "ItemSelector", &[])? } else { one.sight(input).template(selector)? }
            };
            chosen.push((item, picked));
        }
        self.note("afterItemSelector", &chosen.iter().map(|c| c.1.clone()).collect());
        if let Some(m) = &self.mock { return mocked(m) }
        if far { return self.far_map(h, input, p, chosen, most, prev).await }

        self.event("MapStateStarted", prev, Some(("mapStateStartedEventDetails", json!({"length": chosen.len()}))));
        let start = *prev;
        let count = chosen.len();
        let mut going = futures_util::stream::iter(chosen.into_iter().enumerate().map(|(i, (item, v))| async move {
            let mut mine = start;
            let about = json!({"name": h.name, "index": i});
            self.event("MapIterationStarted", &mut mine, Some(("mapIterationStartedEventDetails", about.clone())));
            let r = self.states(p, h.ata, text(p, "StartAt").into(), v, h.vars.clone(), Some(item), &mut mine, false).await;
            match &r {
                Ok(_) => self.event("MapIterationSucceeded", &mut mine, Some(("mapIterationSucceededEventDetails", about))),
                Err(_) => self.event("MapIterationFailed", &mut mine, Some(("mapIterationFailedEventDetails", about))),
            }
            (i, r, mine)
        })).buffer_unordered(if most == 0 { 40 } else { most.min(40) });
        let mut out = vec![Value::Null; count];
        while let Some((i, r, last)) = going.next().await {
            *prev = last;
            match r { Ok(v) => out[i] = v, Err(f) => { self.event("MapStateFailed", prev, None); return Err(f) } }
        }
        self.event("MapStateSucceeded", prev, None);
        Ok(json!(out))
    }

    /// A distributed map: every item, or batch of them, is an execution of its own.
    async fn far_map(&self, h: &Here<'_>, input: &Value, p: &Value, chosen: Vec<(Value, Value)>, most: usize, prev: &mut i64) -> Result<Value, Fail> {
        let s = h.s;
        let label = s["Label"].as_str().map_or_else(|| h.name.chars().filter(|c| c.is_ascii_alphanumeric()).take(40).collect(), String::from);
        let id = uuid::Uuid::new_v4().to_string();
        let name = text(&self.machine, "name").to_string();
        let map_arn = format!("arn:aws:states:{}:{}:mapRun:{name}/{label}:{id}", self.region, self.account);
        // ---- batches ----
        let b = if h.ata { h.fill(&s["ItemBatcher"], "ItemBatcher", &[])? } else { h.sight(input).template(&s["ItemBatcher"])? };
        let size = |k: &str| -> Result<Option<usize>, Fail> { match b[format!("{k}Path")].as_str() { Some(p) => Ok(h.sight(input).path(p)?.as_u64().map(|n| n as usize)), None => Ok(b[k].as_u64().map(|n| n as usize)) } };
        let (count, bytes) = (size("MaxItemsPerBatch")?.unwrap_or(usize::MAX).max(1), size("MaxInputBytesPerBatch")?.unwrap_or(MOST_BYTES).min(MOST_BYTES));
        let total_items = chosen.len();
        let inputs: Vec<(Value, usize)> = if b.is_null() { chosen.into_iter().map(|c| (c.1, 1)).collect() } else {
            let (mut out, mut now, mut held) = (vec![], vec![], 0);
            for (_, v) in chosen {
                let n = v.to_string().len();
                if !now.is_empty() && (now.len() >= count || held + n > bytes) { out.push(std::mem::take(&mut now)); held = 0 }
                held += n;
                now.push(v);
            }
            if !now.is_empty() { out.push(now) }
            out.into_iter().map(|items: Vec<Value>| { let n = items.len(); let mut v = json!({"Items": items}); if !b["BatchInput"].is_null() { v["BatchInput"] = b["BatchInput"].clone() } (v, n) }).collect()
        };
        let allowed = (h.count("ToleratedFailureCount", input)?, h.count("ToleratedFailurePercentage", input)?);
        let mut record = json!({"mapRunArn": map_arn, "executionArn": self.arn, "status": "RUNNING", "startDate": now_ms() as f64 / 1000.0, "maxConcurrency": most, "toleratedFailureCount": allowed.0.unwrap_or(0.0) as i64, "toleratedFailurePercentage": allowed.1.unwrap_or(0.0), "redriveCount": 0});
        let empty = json!({"pending": 0, "running": 0, "succeeded": 0, "failed": 0, "timedOut": 0, "aborted": 0, "total": 0, "resultsWritten": 0});
        (record["itemCounts"], record["executionCounts"]) = (empty.clone(), empty);
        (record["itemCounts"]["total"], record["executionCounts"]["total"]) = (json!(total_items), json!(inputs.len()));
        self.sfn.save_map(&record);
        self.event("MapRunStarted", prev, Some(("mapRunStartedEventDetails", json!({"mapRunArn": map_arn}))));

        // ---- run them ----
        let mut machine = self.machine.clone();
        machine["stateMachineArn"] = json!(format!("{}/{label}", text(&self.machine, "stateMachineArn")));
        machine["name"] = json!(format!("{name}/{label}"));
        machine["Parsed"] = p.clone();
        if h.ata { machine["Parsed"]["QueryLanguage"] = json!("JSONata") }
        let express = p["ProcessorConfig"]["ExecutionType"] == "EXPRESS";
        let total = inputs.len();
        let mut going = futures_util::stream::iter(inputs.into_iter().enumerate().map(|(i, (v, n))| {
            let (machine, map_arn, name) = (machine.clone(), map_arn.clone(), &name);
            async move {
                let child = self.sfn.child(self, machine, &label_arn(self, name, &map_arn), v, express, &map_arn);
                let _stop = StopWith(child.clone());
                let r = self.sfn.follow(&child).await;
                (i, n, child.arn.clone(), r)
            }
        })).buffer_unordered(if most == 0 { 100 } else { most.min(100) });
        let (mut out, mut lost, mut lost_items) = (vec![Value::Null; total], 0.0, 0.0);
        let mut results = vec![];
        let mut failed = None;
        while let Some((i, n, _, r)) = going.next().await {
            let how = match text(&r, "status") { "SUCCEEDED" => "succeeded", "TIMED_OUT" => "timedOut", "ABORTED" => "aborted", _ => "failed" };
            for (k, n) in [("itemCounts", n as i64), ("executionCounts", 1)] { record[k][how] = json!(record[k][how].as_i64().unwrap_or(0) + n) }
            if how == "succeeded" { out[i] = serde_json::from_str(text(&r, "output")).unwrap_or_default() } else { lost += 1.0; lost_items += n as f64 }
            results.push(r);
            let over = lost > 0.0 && match allowed { (None, None) => true, (c, p) => c.is_some_and(|c| lost_items > c) || p.is_some_and(|p| lost / total as f64 * 100.0 > p) };
            if over { failed = Some(Fail::new("States.ExceedToleratedFailureThreshold", "The specified tolerated failure threshold was exceeded")); break }
        }
        drop(going);
        let mut answer = json!(out.into_iter().filter(|v| !v.is_null()).collect::<Vec<_>>());
        if !s["ResultWriter"].is_null() {
            let mut w = s["ResultWriter"].clone();
            w = if h.ata { h.fill(&w, "ResultWriter", &[])? } else { w["Parameters"] = h.sight(input).template(&w["Parameters"])?; w };
            if !w["Resource"].is_null() {
                match super::items::write(self, &w, &map_arn, &id, &results).await {
                    Ok(v) => { record["itemCounts"]["resultsWritten"] = json!(results.len()); record["executionCounts"]["resultsWritten"] = json!(results.len()); answer = v }
                    Err(f) => { failed.get_or_insert(f); }
                }
            }
        }
        record["status"] = json!(if failed.is_some() { "FAILED" } else { "SUCCEEDED" });
        record["stopDate"] = json!(now_ms() as f64 / 1000.0);
        self.sfn.save_map(&record);
        match failed {
            Some(f) => { self.event("MapRunFailed", prev, Some(("mapRunFailedEventDetails", json!({"error": f.error, "cause": f.cause})))); Err(f) }
            None => { self.event("MapRunSucceeded", prev, None); Ok(answer) }
        }
    }

    /// Runs a single state for `TestState`.
    pub async fn test(&self, name: &str, s: &Value, ata: bool, vars: Vars, retried: i64) -> Value {
        let mut prev = 0;
        let context = self.context(name, &iso(now_ms()), retried, None);
        let h = Here { name, s, ata, input: &self.input, vars: &vars, context };
        let work = self.attempt(&h, &mut prev, "test");
        let r = tokio::time::timeout(Duration::from_secs(300), work).await.unwrap_or_else(|_| Err(Fail::new("States.Timeout", "TestState can run for at most 5 minutes")));
        let mut out = match r {
            Ok((d, new)) => {
                if !new.is_empty() { self.note("variables", &json!(new)) }
                json!({"status": "SUCCEEDED", "output": d.output.to_string(), "nextState": d.next})
            }
            Err(f) => {
                let retry = s["Retry"].as_array().into_iter().flatten().enumerate().find(|(_, r)| covers(&r["ErrorEquals"], &f.error) && retried < r["MaxAttempts"].as_i64().unwrap_or(3));
                let mut v = json!({"status": "FAILED", "error": f.error, "cause": f.cause});
                if let Some((i, r)) = retry {
                    v["status"] = json!("RETRIABLE");
                    self.note("errorDetails", &json!({"retryIndex": i, "retryBackoffIntervalSeconds": pause(r, retried, false) as i64}));
                } else if let Ok(Some((i, (d, _)))) = self.caught(&h, &f) {
                    (v["status"], v["output"], v["nextState"]) = (json!("CAUGHT_ERROR"), json!(d.output.to_string()), json!(d.next));
                    self.note("errorDetails", &json!({"catchIndex": i}));
                }
                v
            }
        };
        out.as_object_mut().unwrap().retain(|_, v| !v.is_null());
        out
    }
}

/// Stops a child execution when its map gives up on it.
struct StopWith(Arc<Run>);
impl Drop for StopWith {
    fn drop(&mut self) {
        self.0.stop.send_if_modified(|s| { let new = s.is_none(); if new { *s = Some(("ABORTED", Fail::new("", "The map run was stopped"))) } new });
    }
}
fn label_arn(r: &Run, name: &str, map_arn: &str) -> String {
    let label = map_arn.split(":mapRun:").nth(1).and_then(|p| p.split('/').nth(1)).and_then(|p| p.split(':').next()).unwrap_or("map");
    format!("arn:aws:states:{}:{}:execution:{name}/{label}:{}", r.region, r.account, uuid::Uuid::new_v4())
}
fn mocked(m: &Value) -> Result<Value, Fail> {
    if let Some(r) = m["result"].as_str() { return serde_json::from_str(r).map_err(|e| Fail::runtime(format!("The mocked result is not JSON: {e}"))) }
    Err(Fail::new(text(&m["errorOutput"], "error"), text(&m["errorOutput"], "cause")))
}
fn crc(s: &str) -> u32 {
    s.bytes().fold(5381u32, |h, b| h.wrapping_mul(33) ^ u32::from(b))
}
/// Seconds to wait before a retry.
fn pause(r: &Value, tried: i64, random: bool) -> f64 {
    let mut n = r["IntervalSeconds"].as_f64().unwrap_or(1.0) * r["BackoffRate"].as_f64().unwrap_or(2.0).powi(tried as i32);
    if let Some(most) = r["MaxDelaySeconds"].as_f64() { n = n.min(most) }
    if random && r["JitterStrategy"] == "FULL" { n *= f64::from(uuid::Uuid::new_v4().as_u128() as u32) / f64::from(u32::MAX) }
    n.min(31_622_400.0)
}
/// Applies `ResultPath`.
fn place(s: &Value, input: &Value, result: Value) -> Result<Value, Fail> {
    match &s["ResultPath"] {
        Value::Null if s.as_object().is_some_and(|o| o.contains_key("ResultPath")) => Ok(input.clone()),
        Value::String(p) if p != "$" => {
            let mut out = if input.is_null() { json!({}) } else { input.clone() };
            let bad = |why: String| Fail::new("States.ResultPathMatchFailure", format!("Unable to apply ReferencePath {p} to input {}: {why}", short(input)));
            Path::parse(p).ok_or_else(|| bad("it is not a path".into()))?.set(&mut out, result).map_err(bad)?;
            Ok(out)
        }
        _ => Ok(result),
    }
}

fn rule(c: &Value, at: &Sight) -> Result<bool, Fail> {
    if let Some(all) = c["And"].as_array() { for r in all { if !rule(r, at)? { return Ok(false) } } return Ok(true) }
    if let Some(all) = c["Or"].as_array() { for r in all { if rule(r, at)? { return Ok(true) } } return Ok(false) }
    if !c["Not"].is_null() { return Ok(!rule(&c["Not"], at)?) }
    let Some((op, want)) = c.as_object().into_iter().flatten().find(|(k, _)| comparison(k).is_some()) else { return Ok(false) };
    let (kind, how, path) = comparison(op).unwrap();
    let found = at.find(text(c, "Variable"))?;
    let yes = want.as_bool().unwrap_or(true);
    if kind == "IsPresent" { return Ok(found.is_some() == yes) }
    let v = found.ok_or_else(|| Fail::runtime(format!("Invalid path '{}': The choice state's condition path references an invalid value.", text(c, "Variable"))))?;
    let want = if path { at.path(want.as_str().unwrap_or(""))? } else { want.clone() };
    let time = |v: &Value| v.as_str().filter(|s| s.contains('T')).and_then(jsonata::read_iso);
    let order = match kind {
        "IsNull" => return Ok(v.is_null() == yes),
        "IsNumeric" => return Ok(v.is_number() == yes),
        "IsString" => return Ok(v.is_string() == yes),
        "IsBoolean" => return Ok(v.is_boolean() == yes),
        "IsTimestamp" => return Ok(time(&v).is_some() == yes),
        "StringMatches" => return Ok(v.as_str().is_some_and(|s| matches(want.as_str().unwrap_or(""), s))),
        "String" => v.as_str().zip(want.as_str()).map(|(a, b)| a.cmp(b)),
        "Numeric" => v.as_f64().zip(want.as_f64()).and_then(|(a, b)| a.partial_cmp(&b)),
        "Boolean" => v.as_bool().zip(want.as_bool()).map(|(a, b)| a.cmp(&b)),
        _ => time(&v).zip(time(&want)).map(|(a, b)| a.cmp(&b)),
    };
    Ok(order.is_some_and(|o| match how { "Equals" => o.is_eq(), "LessThan" => o.is_lt(), "GreaterThan" => o.is_gt(), "LessThanEquals" => o.is_le(), _ => o.is_ge() }))
}
/// `*` stands for anything, and `\*` for a star.
fn matches(p: &str, s: &str) -> bool {
    let mut r = String::from("^(?s:");
    let mut c = p.chars();
    while let Some(x) = c.next() { match x { '*' => r += ".*", '\\' => r += &regex_lite::escape(&c.next().unwrap_or('\\').to_string()), x => r += &regex_lite::escape(&x.to_string()) } }
    regex_lite::Regex::new(&(r + ")$")).is_ok_and(|r| r.is_match(s))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rules_and_errors() {
        let (input, none, vars) = (json!({"n": 5, "s": "log-1.txt", "t": "2024-01-01T00:00:00Z", "z": null}), json!({}), Map::new());
        let at = Sight { input: &input, context: &none, vars: &vars };
        let yes = |c: Value| rule(&c, &at).unwrap();
        assert!(yes(json!({"Variable": "$.n", "NumericGreaterThan": 4})) && !yes(json!({"Variable": "$.n", "StringEquals": "5"})) && yes(json!({"Variable": "$.s", "StringMatches": "log-*.txt"})));
        assert!(yes(json!({"And": [{"Variable": "$.z", "IsNull": true}, {"Not": {"Variable": "$.q", "IsPresent": true}}]})) && yes(json!({"Variable": "$.t", "TimestampLessThan": "2024-01-01T01:00:00+00:00"})) && yes(json!({"Variable": "$.n", "NumericEqualsPath": "$.n"})));
        assert!(rule(&json!({"Variable": "$.q", "IsNull": true}), &at).is_err());
        assert!(covers(&json!(["States.ALL"]), "X") && !covers(&json!(["States.ALL"]), "States.Runtime") && !covers(&json!(["States.TaskFailed"]), "States.Timeout") && covers(&json!(["States.Timeout"]), "States.HeartbeatTimeout"));
        assert_eq!((pause(&json!({"IntervalSeconds": 2, "BackoffRate": 3}), 2, false), pause(&json!({"MaxDelaySeconds": 3}), 5, false)), (18.0, 3.0));
        assert_eq!(place(&json!({"ResultPath": "$.a.b"}), &json!({"x": 1}), json!(2)).unwrap(), json!({"x": 1, "a": {"b": 2}}));
        assert_eq!(place(&json!({"ResultPath": null}), &json!({"x": 1}), json!(2)).unwrap(), json!({"x": 1}));
    }
}
