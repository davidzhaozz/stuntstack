//! Checks a state machine definition the way Step Functions does before saving it.
use super::intrinsic::{valid_call, valid_path};
use crate::jsonata;
use serde_json::{Map, Value, json};

struct Check {
    express: bool,
    found: Vec<Value>,
    names: Vec<String>,
}

/// The text inside `{% ... %}`.
pub fn expression(s: &str) -> Option<&str> {
    s.strip_prefix("{%")?.strip_suffix("%}")
}

const COMMON: &str = "Type Comment QueryLanguage";
const PATHS: &str = "InputPath OutputPath";
const COMPARE: [&str; 5] = ["Equals", "LessThan", "GreaterThan", "LessThanEquals", "GreaterThanEquals"];

/// The operator of a choice rule, such as `NumericLessThanPath`: its kind, comparison, and whether it takes a path.
pub fn comparison(op: &str) -> Option<(&str, &str, bool)> {
    if ["IsNull", "IsPresent", "IsNumeric", "IsString", "IsBoolean", "IsTimestamp", "StringMatches"].contains(&op) { return Some((op, "", false)) }
    let (op, path) = op.strip_suffix("Path").map_or((op, false), |o| (o, true));
    let kind = ["String", "Numeric", "Timestamp", "Boolean"].into_iter().find(|k| op.starts_with(k))?;
    let how = &op[kind.len()..];
    (COMPARE.contains(&how) && (kind != "Boolean" || how == "Equals")).then_some((kind, how, path))
}

impl Check {
    fn say(&mut self, code: &str, at: &str, m: impl std::fmt::Display) {
        self.found.push(json!({"severity": "ERROR", "code": code, "message": m.to_string(), "location": at}));
    }
    fn wrong(&mut self, at: &str, m: impl std::fmt::Display) {
        self.say("SCHEMA_VALIDATION_FAILED", at, m);
    }

    fn machine(&mut self, m: &Value, at: &str, ata: bool, extra: &str) {
        let Some(o) = m.as_object() else { return self.wrong(at, "The value must be an object") };
        for k in o.keys() {
            if !format!("StartAt States Comment {extra}").split(' ').any(|a| a == k) { self.wrong(&format!("{at}/{k}"), format!("Field '{k}' is not supported")) }
        }
        let Some(states) = m["States"].as_object().filter(|s| !s.is_empty()) else { return self.wrong(&format!("{at}/States"), "The field 'States' is required and must have at least one state") };
        match m["StartAt"].as_str() {
            None => self.wrong(&format!("{at}/StartAt"), "The field 'StartAt' is required but was missing"),
            Some(s) if !states.contains_key(s) => self.say("MISSING_TRANSITION_TARGET", &format!("{at}/StartAt"), format!("Missing 'Next' target: {s}")),
            _ => {}
        }
        let mut reached: Vec<&str> = m["StartAt"].as_str().into_iter().collect();
        let mut ends = false;
        for (name, s) in states {
            let at = format!("{at}/States/{name}");
            if name.chars().count() > 80 { self.wrong(&at, "A state name must have at most 80 characters") }
            if self.names.contains(name) { self.say("DUPLICATE_STATE_NAME", &at, format!("The state name '{name}' is used more than once")) }
            self.names.push(name.clone());
            ends |= s["End"] == true || matches!(s["Type"].as_str(), Some("Succeed" | "Fail"));
            let mut to: Vec<(&str, String)> = s["Next"].as_str().map(|n| (n, format!("{at}/Next"))).into_iter().collect();
            to.extend(s["Default"].as_str().map(|n| (n, format!("{at}/Default"))));
            for list in ["Choices", "Catch"] {
                for (i, c) in s[list].as_array().into_iter().flatten().enumerate() { to.extend(c["Next"].as_str().map(|n| (n, format!("{at}/{list}[{i}]/Next")))) }
            }
            for (n, at) in to {
                if !states.contains_key(n) { self.say("MISSING_TRANSITION_TARGET", &at, format!("Missing 'Next' target: {n}")) }
                if n != name { reached.push(n) }
            }
            self.state(s, &at, ata);
        }
        for name in states.keys() {
            if !reached.contains(&name.as_str()) { self.say("MISSING_TRANSITION_TARGET", &format!("{at}/States/{name}"), format!("State \"{name}\" is not reachable.")) }
        }
        // A loop that leaves only through an error is allowed, but one with no way out is not.
        if !ends && !states.values().any(|s| s["Type"] == "Choice") { self.say("NO_TERMINAL_STATE", at, "No terminal state. Set \"End\": true, or add a Succeed or Fail state") }
    }

    fn state(&mut self, s: &Value, at: &str, ata: bool) {
        let Some(o) = s.as_object() else { return self.wrong(at, "The value must be an object") };
        let ata = match s["QueryLanguage"].as_str() {
            Some("JSONata") => true,
            Some("JSONPath") if ata => { self.wrong(&format!("{at}/QueryLanguage"), "'QueryLanguage' can not be 'JSONPath' if set to 'JSONata' for whole state machine"); true }
            _ => ata,
        };
        let kind = s["Type"].as_str().unwrap_or("");
        // Fields of each type: for both languages, for JSONPath only, for JSONata only, and the ones it needs.
        let (both, paths, atas, needs) = match kind {
            "Task" => ("Resource Next End Retry Catch TimeoutSeconds HeartbeatSeconds Assign Credentials", "InputPath OutputPath Parameters ResultSelector ResultPath TimeoutSecondsPath HeartbeatSecondsPath", "Arguments Output", "Resource"),
            "Pass" => ("Next End Assign", "InputPath OutputPath Parameters ResultPath Result", "Output", ""),
            "Wait" => ("Next End Assign Seconds Timestamp", "InputPath OutputPath SecondsPath TimestampPath", "Output", ""),
            "Choice" => ("Choices Default Assign", PATHS, "Output", "Choices"),
            "Succeed" => ("", PATHS, "Output", ""),
            "Fail" => ("Error Cause", "ErrorPath CausePath", "", ""),
            "Parallel" => ("Branches Next End Retry Catch Assign", "InputPath OutputPath Parameters ResultSelector ResultPath", "Arguments Output", "Branches"),
            "Map" => ("ItemProcessor Iterator ItemSelector ItemReader ItemBatcher ResultWriter MaxConcurrency ToleratedFailureCount ToleratedFailurePercentage Label Next End Retry Catch Assign", "InputPath OutputPath Parameters ItemsPath ResultSelector ResultPath MaxConcurrencyPath ToleratedFailureCountPath ToleratedFailurePercentagePath", "Items Output", ""),
            "" => return self.wrong(&format!("{at}/Type"), "The field 'Type' is required but was missing"),
            t => return self.wrong(&format!("{at}/Type"), format!("'{t}' is not a valid state type")),
        };
        let has = |l: &str, k: &str| l.split(' ').any(|x| x == k);
        for k in o.keys() {
            if has(COMMON, k) || has(both, k) || has(if ata { atas } else { paths }, k) { continue }
            let why = if has(paths, k) || has(atas, k) { format!("The QueryLanguage '{}' does not support the field '{k}'", if ata { "JSONata" } else { "JSONPath" }) } else { format!("Field '{k}' is not supported") };
            self.wrong(&format!("{at}/{k}"), why);
        }
        for k in needs.split(' ').filter(|k| !k.is_empty()) {
            if s[k].is_null() { self.wrong(at, format!("The field '{k}' is required but was missing")) }
        }
        if has(both, "Next") {
            match (o.contains_key("Next"), s["End"] == true) {
                (false, false) => self.wrong(at, "These fields are required: [Next, End]. One of them must be set"),
                (true, true) => self.wrong(at, "Only one of 'Next' and 'End' can be set"),
                _ => {}
            }
        }
        for k in ["InputPath", "OutputPath", "ResultPath", "ItemsPath", "SecondsPath", "TimestampPath", "TimeoutSecondsPath", "HeartbeatSecondsPath", "MaxConcurrencyPath", "ErrorPath", "CausePath"] {
            if let Some(p) = s[k].as_str() && !valid_path(p) && !(["ErrorPath", "CausePath"].contains(&k) && valid_call(p)) { self.wrong(&format!("{at}/{k}"), format!("The value for the field '{k}' must be a valid JSONPath")) }
        }
        for k in ["Parameters", "ResultSelector", "Arguments", "Assign", "Output", "ItemSelector", "Condition", "Items", "Seconds", "Timestamp", "TimeoutSeconds", "HeartbeatSeconds", "Error", "Cause", "ItemReader", "ItemBatcher", "ResultWriter", "MaxConcurrency", "Credentials"] {
            if !s[k].is_null() { self.payload(&s[k], &format!("{at}/{k}"), ata) }
        }
        if let Some(a) = s["Assign"].as_object() {
            for k in a.keys() {
                let name = k.strip_suffix(".$").unwrap_or(k);
                if name == "states" || !name.starts_with(|c: char| c.is_alphabetic()) || !name.chars().all(|c| c.is_alphanumeric() || c == '_') || name.len() > 80 { self.wrong(&format!("{at}/Assign/{k}"), format!("'{name}' is not a valid variable name")) }
            }
        }
        for (i, r) in s["Retry"].as_array().into_iter().flatten().enumerate() { self.errors(r, &format!("{at}/Retry[{i}]"), "ErrorEquals IntervalSeconds MaxAttempts BackoffRate MaxDelaySeconds JitterStrategy Comment", i + 1 == s["Retry"].as_array().unwrap().len()) }
        for (i, c) in s["Catch"].as_array().into_iter().flatten().enumerate() {
            let at = format!("{at}/Catch[{i}]");
            self.errors(c, &at, if ata { "ErrorEquals Next Output Assign Comment" } else { "ErrorEquals Next ResultPath Assign Comment" }, i + 1 == s["Catch"].as_array().unwrap().len());
            if c["Next"].is_null() { self.wrong(&at, "The field 'Next' is required but was missing") }
            for k in ["Assign", "Output"] { if !c[k].is_null() { self.payload(&c[k], &format!("{at}/{k}"), ata) } }
        }
        match kind {
            "Task" => self.task(s, at),
            "Wait" => {
                if ["Seconds", "SecondsPath", "Timestamp", "TimestampPath"].iter().filter(|k| !s[**k].is_null()).count() != 1 { self.wrong(at, "A Wait state must have exactly one of 'Seconds', 'Timestamp', 'SecondsPath' and 'TimestampPath'") }
                if let Some(t) = s["Timestamp"].as_str().filter(|t| expression(t).is_none()) && jsonata::read_iso(t).is_none() { self.wrong(&format!("{at}/Timestamp"), "The value must be a timestamp such as 2024-08-18T17:33:00Z") }
            }
            "Choice" => {
                if s["Choices"].as_array().is_some_and(Vec::is_empty) { self.wrong(&format!("{at}/Choices"), "'Choices' must have at least one rule") }
                for (i, c) in s["Choices"].as_array().into_iter().flatten().enumerate() {
                    let at = format!("{at}/Choices[{i}]");
                    if c["Next"].is_null() { self.wrong(&at, "The field 'Next' is required but was missing") }
                    for k in ["Assign", "Output"] { if !c[k].is_null() { self.payload(&c[k], &format!("{at}/{k}"), ata) } }
                    if ata {
                        match &c["Condition"] { Value::Null => self.wrong(&at, "The field 'Condition' is required but was missing"), v => self.payload(v, &format!("{at}/Condition"), ata) }
                    } else { self.rule(c, &at, true) }
                }
            }
            "Parallel" => {
                if s["Branches"].as_array().is_some_and(Vec::is_empty) { self.wrong(&format!("{at}/Branches"), "'Branches' must have at least one branch") }
                for (i, b) in s["Branches"].as_array().into_iter().flatten().enumerate() { self.machine(b, &format!("{at}/Branches[{i}]"), ata, "") }
            }
            "Map" => {
                let field = if s["ItemProcessor"].is_null() { "Iterator" } else { "ItemProcessor" };
                let p = &s[field];
                if p.is_null() { return self.wrong(at, "The field 'ItemProcessor' is required but was missing") }
                let far = p["ProcessorConfig"]["Mode"] == "DISTRIBUTED";
                if far && self.express { self.wrong(at, "Distributed Map is not supported in Express workflows") }
                if far && !matches!(p["ProcessorConfig"]["ExecutionType"].as_str(), Some("STANDARD" | "EXPRESS")) { self.wrong(&format!("{at}/{field}/ProcessorConfig"), "'ExecutionType' must be STANDARD or EXPRESS for a distributed map") }
                if !far { for k in ["ItemReader", "ItemBatcher", "ResultWriter", "ToleratedFailureCount", "ToleratedFailurePercentage", "Label"] { if !s[k].is_null() { self.wrong(&format!("{at}/{k}"), format!("'{k}' needs a distributed map")) } } }
                if let Some(r) = s["ItemReader"]["Resource"].as_str() && !["arn:aws:states:::s3:getObject", "arn:aws:states:::s3:listObjectsV2"].contains(&r) { self.wrong(&format!("{at}/ItemReader/Resource"), format!("'{r}' is not supported")) }
                if let Some(t) = s["ItemReader"]["ReaderConfig"]["InputType"].as_str() && !["JSON", "JSONL", "CSV"].contains(&t) { self.say("NOT_IMPLEMENTED", &format!("{at}/ItemReader/ReaderConfig"), format!("Reading {t} is not implemented by this emulator yet")) }
                let was = self.express;
                if far { self.express = p["ProcessorConfig"]["ExecutionType"] == "EXPRESS" }
                self.machine(p, &format!("{at}/{field}"), ata, "ProcessorConfig");
                self.express = was;
            }
            _ => {}
        }
    }

    fn errors(&mut self, r: &Value, at: &str, fields: &str, last: bool) {
        for k in r.as_object().into_iter().flat_map(Map::keys) { if !fields.split(' ').any(|f| f == k) { self.wrong(&format!("{at}/{k}"), format!("Field '{k}' is not supported")) } }
        let all: Vec<&str> = r["ErrorEquals"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if all.is_empty() { return self.wrong(at, "The field 'ErrorEquals' is required and must not be empty") }
        if all.contains(&"States.ALL") && (all.len() > 1 || !last) { self.wrong(&format!("{at}/ErrorEquals"), "States.ALL must appear alone and in the last entry") }
        if r["BackoffRate"].as_f64().is_some_and(|b| b < 1.0) { self.wrong(&format!("{at}/BackoffRate"), "The value must be at least 1.0") }
        if r["IntervalSeconds"].as_i64().is_some_and(|b| b < 1) { self.wrong(&format!("{at}/IntervalSeconds"), "The value must be at least 1") }
        if r["MaxAttempts"].as_i64().is_some_and(|b| b < 0) { self.wrong(&format!("{at}/MaxAttempts"), "The value must be at least 0") }
    }

    fn rule(&mut self, c: &Value, at: &str, top: bool) {
        for k in ["And", "Or"] {
            if let Some(all) = c[k].as_array() { for (i, r) in all.iter().enumerate() { self.rule(r, &format!("{at}/{k}[{i}]"), false) } return }
        }
        if !c["Not"].is_null() { return self.rule(&c["Not"], &format!("{at}/Not"), false) }
        if !top && !c["Next"].is_null() { self.wrong(&format!("{at}/Next"), "'Next' can only be in the outermost rule") }
        if !c["Variable"].as_str().is_some_and(valid_path) { self.wrong(at, "The field 'Variable' is required and must be a JSONPath") }
        let ops: Vec<&String> = c.as_object().into_iter().flat_map(Map::keys).filter(|k| !["Variable", "Next", "Comment", "Assign"].contains(&k.as_str())).collect();
        if ops.len() != 1 { return self.wrong(at, "A choice rule must have exactly one comparison") }
        let Some((kind, _, path)) = comparison(ops[0]) else { return self.wrong(&format!("{at}/{}", ops[0]), format!("Field '{}' is not supported", ops[0])) };
        let v = &c[ops[0]];
        let fits = match kind { _ if path => v.as_str().is_some_and(valid_path), "Numeric" => v.is_number(), "Boolean" => v.is_boolean(), "String" | "StringMatches" => v.is_string(), "Timestamp" => v.as_str().is_some_and(|t| jsonata::read_iso(t).is_some()), _ => v.is_boolean() };
        if !fits { self.wrong(&format!("{at}/{}", ops[0]), "The value has the wrong type") }
    }

    /// Paths, functions and expressions inside a value.
    fn payload(&mut self, v: &Value, at: &str, ata: bool) {
        match v {
            Value::Object(o) => for (k, v) in o {
                let at = format!("{at}/{k}");
                if !ata && k.ends_with(".$") {
                    if !v.as_str().is_some_and(|s| if s.starts_with('$') { valid_path(s) } else { valid_call(s) }) { self.wrong(&at, format!("The value for the field '{k}' must be a valid JSONPath or a valid intrinsic function call")) }
                } else { self.payload(v, &at, ata) }
            },
            Value::Array(a) => for (i, v) in a.iter().enumerate() { self.payload(v, &format!("{at}[{i}]"), ata) },
            Value::String(s) if ata => {
                if let Some(e) = expression(s) {
                    if let Err(p) = jsonata::check(e) { self.wrong(at, format!("Failed to parse the JSONata expression: {}", p.message)) }
                } else if s.starts_with("{%") || s.ends_with("%}") { self.wrong(at, "A JSONata expression must start with {% and end with %}") }
            }
            _ => {}
        }
    }

    fn task(&mut self, s: &Value, at: &str) {
        let r = s["Resource"].as_str().unwrap_or("");
        let at_r = format!("{at}/Resource");
        if !r.starts_with("arn:") { return self.wrong(&at_r, format!("Value is not a valid resource ARN: '{r}'")) }
        if let Err(why) = super::task::Kind::read(r) { return self.say(if why.contains("emulator") { "NOT_IMPLEMENTED" } else { "SCHEMA_VALIDATION_FAILED" }, &at_r, why) }
        if self.express && (r.contains(":activity:") || r.contains(".sync") || r.ends_with(".waitForTaskToken")) { self.wrong(&at_r, "Express workflows do not support activities, .sync or .waitForTaskToken") }
        if r.ends_with(".waitForTaskToken") {
            let sent = format!("{}{}", s["Parameters"], s["Arguments"]);
            if !sent.contains("Task.Token") { self.wrong(at, "The task token has to be passed on: use \"$$.Task.Token\" in 'Parameters', or $states.context.Task.Token in 'Arguments'") }
        }
        let (t, h) = (s["TimeoutSeconds"].as_i64(), s["HeartbeatSeconds"].as_i64());
        if t.is_some_and(|t| t < 1) || h.is_some_and(|h| h < 1) { self.wrong(at, "Timeouts must be at least 1 second") }
        if let (Some(t), Some(h)) = (t, h) && h >= t { self.wrong(&format!("{at}/HeartbeatSeconds"), "'HeartbeatSeconds' must be smaller than 'TimeoutSeconds'") }
    }
}

/// Everything that is wrong with a definition.
pub fn check(definition: &str, express: bool) -> (Value, Vec<Value>) {
    let m: Value = match serde_json::from_str(definition) {
        Ok(m) => m,
        Err(e) => return (Value::Null, vec![json!({"severity": "ERROR", "code": "INVALID_JSON_DESCRIPTION", "message": e.to_string(), "location": "/"})]),
    };
    let mut c = Check { express, found: vec![], names: vec![] };
    c.machine(&m, "", m["QueryLanguage"] == "JSONata", "Version TimeoutSeconds QueryLanguage");
    (m, c.found)
}
/// The same for one state on its own, as `TestState` takes it.
pub fn check_state(s: &Value, ata: bool) -> Vec<Value> {
    let mut c = Check { express: false, found: vec![], names: vec![] };
    let mut s = s.clone();
    if let Some(o) = s.as_object_mut() { if !matches!(s_type(o), "Succeed" | "Fail" | "Choice") && !o.contains_key("Next") { o.insert("End".into(), json!(true)); } }
    c.state(&s, "", ata);
    c.found
}
fn s_type(o: &Map<String, Value>) -> &str {
    o.get("Type").and_then(Value::as_str).unwrap_or("")
}
/// The problems as one line, as Step Functions reports them.
pub fn summary(found: &[Value]) -> String {
    found.iter().map(|d| format!("{}: {} at {}", d["code"].as_str().unwrap_or(""), d["message"].as_str().unwrap_or(""), d["location"].as_str().filter(|l| !l.is_empty()).unwrap_or("/"))).collect::<Vec<_>>().join(", ")
}
