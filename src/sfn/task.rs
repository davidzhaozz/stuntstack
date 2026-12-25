//! What a Task state can do: functions, activities, and calls to other services here.
use super::{Fail, Sfn, run::Run};
use crate::{lambda::Options, own::json_service, util::url_encode};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum How {
    Answer,
    /// Waits for the started job to end. The number is the version of the pattern.
    Sync(u8),
    Token,
}
#[derive(Debug)]
pub enum Kind<'a> {
    Function(&'a str),
    Activity(&'a str),
    /// An integration made for Step Functions (`sdk` is false), or any call of the AWS SDK.
    Call { service: &'a str, action: &'a str, how: How, sdk: bool },
}

/// Services that write their field names in camelCase, while Step Functions uses PascalCase for all.
const CAMEL: [&str; 3] = ["ecs", "states", "logs"];

impl Kind<'_> {
    pub fn read(r: &str) -> Result<Kind<'_>, String> {
        let p: Vec<&str> = r.split(':').collect();
        if p.get(2) == Some(&"lambda") && p.get(5) == Some(&"function") { return Ok(Kind::Function(r)) }
        if p.get(2) == Some(&"states") && p.get(5) == Some(&"activity") { return Ok(Kind::Activity(r)) }
        if p.get(2) != Some(&"states") || p.len() < 7 { return Err(format!("The resource provided {r} is not recognized. The value is not a valid resource ARN, or the resource is not available in this region")) }
        let sdk = p[5] == "aws-sdk";
        let (service, rest) = if sdk { (p[6], p[7..].join(":")) } else { (p[5], p[6..].join(":")) };
        let (action, how) = match rest.split_once('.') {
            None => (rest.as_str(), How::Answer),
            Some((a, "sync")) => (a, How::Sync(1)),
            Some((a, "sync:2")) => (a, How::Sync(2)),
            Some((a, "waitForTaskToken")) => (a, How::Token),
            Some((_, x)) => return Err(format!("'{x}' is not a valid service integration pattern")),
        };
        let size = action.len();
        let from = r.len() - rest.len();
        let action = &r[from..from + size];
        let known = if sdk {
            match service {
                "s3" => ["getObject", "putObject", "deleteObject", "headObject", "listObjectsV2"].contains(&action),
                "sns" => action == "publish",
                "lambda" => action == "invoke",
                "bedrockruntime" => ["invokeModel", "converse"].contains(&action),
                s => json_service(s).is_some(),
            }
        } else {
            matches!((service, action), ("lambda", "invoke") | ("sqs", "sendMessage") | ("sns", "publish") | ("dynamodb", "getItem" | "putItem" | "updateItem" | "deleteItem") | ("events", "putEvents") | ("ecs", "runTask") | ("states", "startExecution") | ("apigateway", "invoke") | ("bedrock", "invokeModel"))
        };
        if !known { return Err(format!("The integration '{r}' is not implemented by this emulator yet")) }
        match how {
            How::Sync(v) if sdk || !matches!((service, v), ("ecs", 1) | ("states", 1 | 2)) => Err(format!("'{r}' does not support .sync")),
            _ => Ok(Kind::Call { service, action, how, sdk }),
        }
    }
}

/// How errors of a service are named.
fn title(service: &str, sdk: bool) -> &str {
    match (service, sdk) {
        ("dynamodb", false) => "DynamoDB",
        ("dynamodb", true) => "DynamoDb",
        ("sqs", false) => "SQS",
        ("sqs", true) => "Sqs",
        ("sns", false) => "SNS",
        ("sns", true) => "Sns",
        ("ecs", false) => "ECS",
        ("ecs", true) => "Ecs",
        ("events" | "eventbridge", _) => "EventBridge",
        ("states", false) => "StepFunctions",
        ("sfn" | "states", true) => "Sfn",
        ("cloudwatchlogs" | "logs", _) => "CloudWatchLogs",
        ("secretsmanager", _) => "SecretsManager",
        ("ssm", _) => "Ssm",
        ("kms", _) => "Kms",
        ("s3", _) => "S3",
        ("lambda", _) => "Lambda",
        ("bedrock", _) => "Bedrock",
        ("bedrockruntime", _) => "BedrockRuntime",
        (s, _) => s,
    }
}
fn refused(service: &str, sdk: bool, status: u16, code: &str, m: &str) -> Fail {
    let code = code.rsplit('.').next().unwrap_or(code);
    let code = if code.ends_with("Exception") || code.is_empty() { code.to_string() } else { format!("{code}Exception") };
    let name = title(service, sdk);
    Fail::new(format!("{name}.{code}"), format!("{m} (Service: {name}, Status Code: {status}, Request ID: {})", uuid::Uuid::new_v4()))
}

/// Changes the first letter of every field name.
pub fn recase(v: Value, upper: bool) -> Value {
    match v {
        Value::Object(o) => o.into_iter().map(|(k, v)| {
            let mut c = k.chars();
            let k = c.next().map_or(String::new(), |f| if upper { f.to_uppercase().chain(c).collect() } else { f.to_lowercase().chain(c).collect() });
            (k, recase(v, upper))
        }).collect(),
        Value::Array(a) => a.into_iter().map(|v| recase(v, upper)).collect(),
        v => v,
    }
}
fn plain(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), String::from)
}
/// Adds what the integrations made for Step Functions tell about the call itself.
fn with_meta(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.insert("SdkHttpMetadata".into(), json!({"HttpStatusCode": 200}));
        o.insert("SdkResponseMetadata".into(), json!({"RequestId": uuid::Uuid::new_v4().to_string()}));
    }
    v
}

/// Undoes something if it is dropped before it is told that all went well.
struct Undo(Option<Box<dyn FnOnce() + Send>>);
impl Drop for Undo {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() { f() }
    }
}

impl Sfn {
    /// Runs a Lambda function. Its own error becomes the task's error.
    pub async fn function(&self, arn: &str, payload: String, trace: Option<String>) -> Result<(Value, u16), Fail> {
        let lambda = self.targets.lambda.get().ok_or_else(|| Fail::new("Lambda.ServiceException", "Lambda has not started yet"))?;
        let r = lambda.invoke(arn, payload.into(), Options { trace, ..Default::default() }).await.map_err(|e| refused("lambda", false, e.status, e.code, &e.message))?;
        let failed = r.error.is_some();
        let b = r.bytes().await;
        let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
        if !failed { return Ok((v, 200)) }
        let kind = v["errorType"].as_str().unwrap_or("Lambda.Unknown").to_string();
        let kind = match kind.as_str() { "Runtime.ExitError" | "Function.TimedOut" => "Lambda.Unknown".to_string(), "Sandbox.Timedout" => "States.TaskFailed".into(), _ => kind };
        Err(Fail::new(kind, String::from_utf8_lossy(&b)))
    }
}

impl Run {
    /// Makes one call and gives its answer. Waiting for a token happens elsewhere.
    pub async fn call(&self, service: &str, action: &str, how: How, sdk: bool, params: Value, trace: Option<String>) -> Result<Value, Fail> {
        let own = &self.sfn.own;
        let (region, account) = (self.region.as_str(), self.account.as_str());
        let need = |k: &str| params[k].as_str().map(String::from).ok_or_else(|| Fail::new("States.Runtime", format!("The field '{k}' is required in the parameters of {service}:{action}")));
        let done = |v: Value| if sdk { v } else { with_meta(v) };
        match (service, action) {
            ("lambda", _) => {
                let name = need("FunctionName")?;
                let arn = if name.starts_with("arn:") { name } else { format!("arn:aws:lambda:{region}:{account}:function:{name}") };
                let payload = match &params["Payload"] { Value::Null => "{}".into(), Value::String(s) if sdk => s.clone(), v => v.to_string() };
                if params["InvocationType"] == "Event" {
                    self.sfn.targets.send(&arn, &payload, Default::default()).map_err(|e| refused("lambda", sdk, 404, "ResourceNotFoundException", &e))?;
                    return Ok(done(json!({"StatusCode": 202})));
                }
                let (v, status) = self.sfn.function(&arn, payload, trace).await?;
                Ok(done(json!({"ExecutedVersion": "$LATEST", "Payload": if sdk { json!(v.to_string()) } else { v }, "StatusCode": status})))
            }
            ("sns", _) => {
                let arn = params["TopicArn"].as_str().or(params["TargetArn"].as_str()).unwrap_or("");
                let mut m = params.clone();
                m["Message"] = json!(plain(&params["Message"]));
                if arn.is_empty() && m["PhoneNumber"].is_null() { need("TopicArn")?; }
                let sns = self.sfn.targets.sns.get().ok_or_else(|| Fail::runtime("SNS has not started yet"))?;
                Ok(done(sns.publish(arn, &m).map_err(|e| refused("sns", sdk, e.status, e.code, &e.message))?))
            }
            ("s3", _) => self.s3(action, &params).await,
            ("bedrock" | "bedrockruntime", _) => {
                let path = format!("/model/{}/{}", crate::util::url_part(&need("ModelId")?), if action == "converse" { "converse" } else { "invoke" });
                let body = match action { "converse" => { let mut p = params.clone(); p.as_object_mut().unwrap().shift_remove("ModelId"); recase(p, false) } _ => params["Body"].as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(params["Body"].clone()) };
                let r = own.request("bedrock", region, account, "POST", &path, &[("content-type", "application/json".into())], body.to_string()).await.map_err(|e| Fail::new("States.TaskFailed", e))?;
                let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
                if r.status >= 300 {
                    let code = r.headers.get("x-amzn-errortype").and_then(|h| h.to_str().ok()).unwrap_or("Unknown").to_string();
                    return Err(refused(service, sdk, r.status, code.split(':').next().unwrap_or(""), v["message"].as_str().unwrap_or("")));
                }
                Ok(match (action, sdk) { ("converse", _) => recase(v, true), (_, true) => json!({"Body": v.to_string(), "ContentType": "application/json"}), _ => json!({"Body": v, "ContentType": "application/json"}) })
            }
            ("apigateway", _) => {
                let at = need("ApiEndpoint")?;
                let id = at.split('.').next().unwrap_or("");
                let mut path = format!("/_api/{id}");
                for k in ["Stage", "Path"] { if let Some(p) = params[k].as_str().filter(|p| !p.is_empty()) { path += &format!("/{}", p.trim_start_matches('/')) } }
                let query: Vec<String> = params["QueryParameters"].as_object().into_iter().flatten().flat_map(|(k, v)| v.as_array().cloned().unwrap_or(vec![v.clone()]).into_iter().map(move |v| format!("{}={}", url_encode(k), url_encode(&plain(&v))))).collect();
                if !query.is_empty() { path += &format!("?{}", query.join("&")) }
                let mut headers: Vec<(&str, String)> = params["Headers"].as_object().into_iter().flatten().map(|(k, v)| (k.as_str(), v.as_array().map_or_else(|| plain(v), |a| a.iter().map(plain).collect::<Vec<_>>().join(",")))).collect();
                if !headers.iter().any(|h| h.0.eq_ignore_ascii_case("content-type")) { headers.push(("content-type", "application/json".into())) }
                let body = if params["RequestBody"].is_null() { String::new() } else { plain(&params["RequestBody"]) };
                let r = own.request("execute-api", region, account, &need("Method")?, &path, &headers, body).await.map_err(|e| Fail::new("ApiGateway.SdkClientException", e))?;
                let text = String::from_utf8_lossy(&r.body).into_owned();
                if r.status >= 400 { return Err(Fail::new(format!("ApiGateway.{}", r.status), text)) }
                let headers: Value = r.headers.keys().map(|k| (k.to_string(), json!(r.headers.get_all(k).iter().filter_map(|v| v.to_str().ok()).collect::<Vec<_>>()))).collect::<serde_json::Map<_, _>>().into();
                Ok(json!({"Headers": headers, "ResponseBody": serde_json::from_str(&text).unwrap_or(json!(text)), "StatusCode": r.status, "StatusText": axum::http::StatusCode::from_u16(r.status).ok().and_then(|s| s.canonical_reason()).unwrap_or("")}))
            }
            _ => self.json_call(service, action, how, sdk, params).await.map(done),
        }
    }

    async fn json_call(&self, service: &str, action: &str, how: How, sdk: bool, mut p: Value) -> Result<Value, Fail> {
        let own = &self.sfn.own;
        let name = json_service(service).map_or(service, |s| s.0);
        let camel = CAMEL.contains(&name);
        // These fields hold text, but Step Functions also takes JSON for them.
        for k in ["MessageBody", "Input", "Message"] { if p[k].is_object() || p[k].is_array() { p[k] = json!(p[k].to_string()) } }
        if name == "events" { for e in p["Entries"].as_array_mut().into_iter().flatten() { if !e["Detail"].is_string() && !e["Detail"].is_null() { e["Detail"] = json!(e["Detail"].to_string()) } } }
        if name == "ecs" && action == "runTask" && !sdk && p["StartedBy"].is_null() { p["StartedBy"] = json!("AWS Step Functions") }
        let op: String = { let mut c = action.chars(); c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect()) };
        let ask = |op: String, input: Value| async move { own.json(name, &op, &self.region, &self.account, &input).await.map_err(|(code, m)| refused(service, sdk, 400, &code, &m)) };
        let v = ask(op, if camel { recase(p.clone(), false) } else { p.clone() }).await?;
        let v = if camel { recase(v, true) } else { v };
        if name == "events" && !sdk && v["FailedEntryCount"].as_i64().is_some_and(|n| n > 0) { return Err(Fail::new("EventBridge.FailedEntry", v.to_string())) }
        if name == "ecs" && action == "runTask" && !sdk && v["Tasks"].as_array().is_some_and(Vec::is_empty) { return Err(Fail::new("AmazonECS.Unknown", v["Failures"].to_string())) }
        let How::Sync(version) = how else { return Ok(v) };

        // Wait for what was started, and stop it if this task ends first.
        let (own2, region, account) = (self.sfn.own.clone(), self.region.clone(), self.account.clone());
        let stop = |op: &'static str, input: Value| Undo(Some(Box::new(move || { tokio::spawn(async move { let _ = own2.json(name_of(op), op, &region, &account, &input).await; }); })));
        if name == "ecs" {
            let (cluster, task) = (v["Tasks"][0]["ClusterArn"].clone(), v["Tasks"][0]["TaskArn"].clone());
            let mut undo = stop("StopTask", json!({"cluster": cluster, "task": task, "reason": "The state machine execution was stopped"}));
            loop {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let t = recase(ask("DescribeTasks".into(), json!({"cluster": cluster, "tasks": [task]})).await?["tasks"][0].clone(), true);
                if t["LastStatus"] != "STOPPED" { continue }
                undo.0 = None;
                let good = t["StopCode"] != "TaskFailedToStart" && t["Containers"].as_array().into_iter().flatten().all(|c| c["ExitCode"] == 0);
                return if good { Ok(t) } else { Err(Fail::new("States.TaskFailed", t.to_string())) };
            }
        }
        let arn = v["ExecutionArn"].clone();
        let mut undo = stop("StopExecution", json!({"executionArn": arn, "error": "States.TaskFailed", "cause": "The execution that started this one was stopped"}));
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let d = ask("DescribeExecution".into(), json!({"executionArn": arn})).await?;
            if d["status"] == "RUNNING" { continue }
            undo.0 = None;
            // Only names on the outside change; input and output are the workflow's own.
            let mut out: serde_json::Map<String, Value> = d.as_object().cloned().unwrap_or_default().into_iter().map(|(k, v)| { let mut c = k.chars(); (c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect()), v) }).collect();
            if d["status"] != "SUCCEEDED" { return Err(Fail::new("States.TaskFailed", Value::Object(out).to_string())) }
            if version == 2 { for k in ["Input", "Output"] { if let Some(v) = out.get(k).and_then(Value::as_str).and_then(|s| serde_json::from_str(s).ok()) { out.insert(k.into(), v); } } }
            return Ok(Value::Object(out));
        }
    }

    async fn s3(&self, action: &str, p: &Value) -> Result<Value, Fail> {
        let bucket = p["Bucket"].as_str().unwrap_or("");
        if bucket.is_empty() { return Err(Fail::runtime("The field 'Bucket' is required")) }
        let key = p["Key"].as_str().unwrap_or("").split('/').map(url_encode).collect::<Vec<_>>().join("/");
        let mut path = format!("/{bucket}/{key}");
        let (mut headers, mut body): (Vec<(&str, String)>, String) = (vec![], String::new());
        let method = match action {
            "getObject" => "GET",
            "headObject" => "HEAD",
            "deleteObject" => "DELETE",
            "putObject" => {
                body = plain(&p["Body"]);
                for (k, h) in [("ContentType", "content-type"), ("CacheControl", "cache-control"), ("ContentDisposition", "content-disposition")] { if let Some(v) = p[k].as_str() { headers.push((h, v.into())) } }
                "PUT"
            }
            _ => {
                path = format!("/{bucket}?list-type=2");
                for (k, q) in [("Prefix", "prefix"), ("Delimiter", "delimiter"), ("MaxKeys", "max-keys"), ("StartAfter", "start-after"), ("ContinuationToken", "continuation-token")] { if !p[k].is_null() { path += &format!("&{q}={}", url_encode(&plain(&p[k]))) } }
                "GET"
            }
        };
        let r = self.sfn.own.request("s3", &self.region, &self.account, method, &path, &headers, body).await.map_err(|e| Fail::new("S3.SdkClientException", e))?;
        let text = String::from_utf8_lossy(&r.body).into_owned();
        let doc = |t: &str| -> Value { roxmltree::Document::parse(t).map_or(Value::Null, |d| tree(d.root_element())) };
        if r.status >= 300 {
            let e = doc(&text);
            return Err(refused("s3", true, r.status, e["Code"].as_str().unwrap_or(if r.status == 404 { "NoSuchKey" } else { "S3" }), e["Message"].as_str().unwrap_or("The request failed")));
        }
        let h = |k: &str| r.headers.get(k).and_then(|v| v.to_str().ok()).map(String::from);
        if action == "listObjectsV2" {
            let mut v = doc(&text);
            // A single entry must still be a list.
            for k in ["Contents", "CommonPrefixes"] { if v[k].is_object() { v[k] = json!([v[k]]) } else if v[k].is_null() && k == "Contents" { v[k] = json!([]) } }
            for c in v["Contents"].as_array_mut().into_iter().flatten() { c["Size"] = json!(plain(&c["Size"]).parse::<i64>().unwrap_or(0)) }
            for k in ["KeyCount", "MaxKeys"] { v[k] = json!(plain(&v[k]).parse::<i64>().unwrap_or(0)) }
            v["IsTruncated"] = json!(v["IsTruncated"] == "true");
            return Ok(v);
        }
        let mut out = json!({});
        for (k, name) in [("ETag", "etag"), ("ContentType", "content-type"), ("LastModified", "last-modified"), ("VersionId", "x-amz-version-id")] { if let Some(v) = h(name) { out[k] = json!(v) } }
        if let Some(n) = h("content-length").and_then(|n| n.parse::<i64>().ok()).filter(|_| action != "putObject") { out["ContentLength"] = json!(n) }
        if action == "getObject" { out["Body"] = json!(text) }
        Ok(out)
    }
}
fn name_of(op: &str) -> &'static str {
    if op == "StopTask" { "ecs" } else { "states" }
}
fn tree(n: roxmltree::Node) -> Value {
    let mut out = serde_json::Map::new();
    for c in n.children().filter(|c| c.is_element()) {
        let (k, v) = (c.tag_name().name().to_string(), tree(c));
        match out.get_mut(&k) {
            Some(Value::Array(a)) => a.push(v),
            Some(old) => *old = json!([old.clone(), v]),
            None => { out.insert(k, v); }
        }
    }
    if out.is_empty() { json!(n.text().unwrap_or("")) } else { Value::Object(out) }
}

/// Kept so that whoever holds a task token can answer it.
pub enum Word {
    Beat,
    Started(String),
    Done(Result<Value, Fail>),
}
pub type Waiters = std::sync::Mutex<std::collections::HashMap<String, tokio::sync::mpsc::UnboundedSender<Word>>>;

/// A token that stops working when its task is over.
pub struct Token {
    pub id: String,
    pub words: tokio::sync::mpsc::UnboundedReceiver<Word>,
    sfn: Arc<Sfn>,
}
impl Token {
    pub fn new(sfn: &Arc<Sfn>) -> Token {
        use base64::Engine;
        let id = base64::prelude::BASE64_STANDARD.encode((0..5).flat_map(|_| *uuid::Uuid::new_v4().as_bytes()).collect::<Vec<u8>>());
        let (say, words) = tokio::sync::mpsc::unbounded_channel();
        super::lock(&sfn.tokens).insert(id.clone(), say);
        Token { id, words, sfn: sfn.clone() }
    }
    /// Waits for an answer. `beat` is the longest silence allowed.
    pub async fn answer(&mut self, beat: Option<Duration>, mut started: impl FnMut(String)) -> Result<Value, Fail> {
        loop {
            let word = match beat {
                Some(b) => tokio::time::timeout(b, self.words.recv()).await.map_err(|_| Fail::new("States.HeartbeatTimeout", "The task sent no heartbeat in time"))?,
                None => self.words.recv().await,
            };
            match word {
                Some(Word::Done(r)) => return r,
                Some(Word::Started(w)) => started(w),
                Some(Word::Beat) => {}
                None => return Err(Fail::runtime("The task can no longer be answered")),
            }
        }
    }
}
impl Drop for Token {
    fn drop(&mut self) {
        super::lock(&self.sfn.tokens).remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resources() {
        assert!(matches!(Kind::read("arn:aws:states:::sqs:sendMessage.waitForTaskToken"), Ok(Kind::Call { service: "sqs", action: "sendMessage", how: How::Token, sdk: false })));
        assert!(matches!(Kind::read("arn:aws:states:::states:startExecution.sync:2"), Ok(Kind::Call { how: How::Sync(2), action: "startExecution", .. })));
        assert!(matches!(Kind::read("arn:aws:states:::aws-sdk:dynamodb:query"), Ok(Kind::Call { service: "dynamodb", action: "query", sdk: true, .. })));
        assert!(Kind::read("arn:aws:states:::glue:startJobRun.sync").is_err() && Kind::read("arn:aws:states:::sqs:sendMessage.sync").is_err() && Kind::read("arn:x").is_err());
        assert_eq!(recase(json!({"Tasks": [{"TaskArn": 1}]}), false), json!({"tasks": [{"taskArn": 1}]}));
    }
}
