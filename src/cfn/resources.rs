//! Creates, changes and deletes one resource, by calling the same APIs that an SDK would.
use super::{Cfn, catalog, template::text};
use crate::{util::{now_ms, url_encode, url_part}, xml};
use base64::{Engine, prelude::BASE64_STANDARD as B64};
use serde_json::{Map, Value, json};
use std::{io::Write, sync::atomic::{AtomicBool, Ordering::Relaxed}, time::Duration};

type Result<T> = std::result::Result<T, String>;

/// A finished resource: what `Ref` gives, and what `Fn::GetAtt` can ask for.
pub struct Made {
    pub id: String,
    pub attrs: Value,
}
fn made(id: impl Into<String>, attrs: Value) -> Result<Made> {
    Ok(Made { id: id.into(), attrs })
}

/// One resource that exists already.
pub struct Old<'a> {
    pub id: &'a str,
    pub props: &'a Value,
    pub attrs: &'a Value,
}

pub struct Do<'a> {
    pub cfn: &'a Cfn,
    pub region: &'a str,
    pub account: &'a str,
    pub stack: &'a str,
    pub stack_id: &'a str,
    pub logical: &'a str,
    pub kind: &'a str,
    /// Set when nobody waits for the result any more.
    pub stop: Option<&'a AtomicBool>,
}

fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}
fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
/// Text, or JSON written as text.
fn doc(v: &Value) -> Value {
    match v { Value::Null => Value::Null, Value::String(_) => v.clone(), v => json!(v.to_string()) }
}
/// Only the named properties, without those that are not given.
fn some(p: &Value, names: &str) -> Value {
    names.split(' ').filter(|n| !p[*n].is_null()).map(|n| (n.to_string(), p[n].clone())).collect::<Map<_, _>>().into()
}
/// Every value inside as text, which is what environment variables and custom resources get.
pub fn words(v: &Value) -> Value {
    match v {
        Value::Object(o) => o.iter().map(|(k, v)| (k.clone(), words(v))).collect::<Map<_, _>>().into(),
        Value::Array(a) => a.iter().map(words).collect(),
        Value::Null => Value::Null,
        v => json!(text(v)),
    }
}
/// `[{"Key": k, "Value": v}]` as `{k: v}`. Some types already use the second form.
fn tag_map(v: &Value) -> Value {
    if v.is_object() { return words(v) }
    list(v).filter_map(|t| Some((t["Key"].as_str()?.to_string(), json!(text(&t["Value"]).unwrap_or_default())))).collect::<Map<_, _>>().into()
}

const NUMBERS: &str = " Timeout MemorySize ReservedConcurrentExecutions BatchSize MaximumBatchingWindowInSeconds MaximumRetryAttempts MaximumRecordAgeInSeconds MaximumEventAgeInSeconds ParallelizationFactor TumblingWindowInSeconds MaximumConcurrency RetentionInDays RetentionDays MaxSessionDuration ReadCapacityUnits WriteCapacityUnits DesiredCount ContainerPort HostPort Port Priority Weight Interval Retries StartPeriod StartTimeout StopTimeout SoftLimit HardLimit SizeInGiB Size TimeoutInMillis AuthorizerResultTtlInSeconds MaximumPercent MinimumHealthyPercent HealthCheckGracePeriodSeconds PendingWindowInDays BurstLimit RateLimit Limit Offset ThrottlingBurstLimit ThrottlingRateLimit MinimumCompressionSize MaxAge RotationPeriodInDays MemoryReservation Cpu Memory PasswordLength AutomaticallyAfterDays TaskCount maxReceiveCount Base SharedMemorySize ";
/// Text stays text below these names.
const TEXTS: &[&str] = &["Value", "Variables", "StageVariables", "SecretString", "Input", "InputTemplate", "Options", "DriverOpts", "DockerLabels", "Labels", "Tags", "ZipFile", "Description", "Command", "EntryPoint", "Name"];

/// Parameters are always text, so numbers and true/false may arrive as words.
pub fn typed(v: &Value, name: &str) -> Value {
    if TEXTS.contains(&name) { return words(v) }
    match v {
        Value::Object(o) => o.iter().map(|(k, v)| (k.clone(), typed(v, k))).collect::<Map<_, _>>().into(),
        Value::Array(a) => a.iter().map(|v| typed(v, name)).collect(),
        Value::String(t) if t == "true" || t == "false" => json!(t == "true"),
        Value::String(t) if NUMBERS.contains(&format!(" {name} ")) => serde_json::from_str::<Value>(t.trim()).ok().filter(Value::is_number).unwrap_or(v.clone()),
        v => v.clone(),
    }
}

/// `EFSVolumeConfiguration` becomes `efsVolumeConfiguration`.
fn lower(k: &str) -> String {
    let run = k.bytes().take_while(u8::is_ascii_uppercase).count();
    let n = if run > 1 && run < k.len() { run - 1 } else { run };
    format!("{}{}", k[..n].to_lowercase(), &k[n..])
}
/// Renames everything the way newer APIs write it. Below `keep`, names are the user's own.
fn camel(v: &Value, keep: &[&str]) -> Value {
    match v {
        Value::Object(o) => o.iter().map(|(k, v)| (lower(k), if keep.contains(&k.as_str()) { v.clone() } else { camel(v, keep) })).collect::<Map<_, _>>().into(),
        Value::Array(a) => a.iter().map(|v| camel(v, keep)).collect(),
        v => v.clone(),
    }
}

/// A module that AWS gives to functions written inside a template, to answer CloudFormation. This is our own.
const ANSWER_JS: &str = r#"exports.SUCCESS = 'SUCCESS'; exports.FAILED = 'FAILED';
exports.send = (event, context, status, data, id, noEcho) => new Promise(done => {
  const body = JSON.stringify({ Status: status, Reason: 'See the log stream: ' + context.logStreamName, PhysicalResourceId: id || context.logStreamName,
    StackId: event.StackId, RequestId: event.RequestId, LogicalResourceId: event.LogicalResourceId, NoEcho: noEcho || false, Data: data });
  const to = new URL(event.ResponseURL);
  const req = require(to.protocol === 'http:' ? 'http' : 'https').request(to, { method: 'PUT', headers: { 'content-type': '', 'content-length': Buffer.byteLength(body) } }, res => { res.resume(); context.done(); done(); });
  req.on('error', e => { console.log('could not answer CloudFormation: ' + e); context.done(); done(); });
  req.end(body);
});
"#;
const ANSWER_PY: &str = r#"import json, urllib.request
SUCCESS = "SUCCESS"
FAILED = "FAILED"

def send(event, context, responseStatus, responseData, physicalResourceId=None, noEcho=False, reason=None):
    body = json.dumps({"Status": responseStatus, "Reason": reason or "See the log stream: " + context.log_stream_name, "PhysicalResourceId": physicalResourceId or context.log_stream_name,
                       "StackId": event["StackId"], "RequestId": event["RequestId"], "LogicalResourceId": event["LogicalResourceId"], "NoEcho": noEcho, "Data": responseData}).encode()
    try:
        urllib.request.urlopen(urllib.request.Request(event["ResponseURL"], body, {"Content-Type": ""}, method="PUT"))
    except Exception as e:
        print("could not answer CloudFormation:", e)
"#;

fn inline(code: &str, runtime: &str) -> Result<String> {
    let files = if runtime.starts_with("nodejs") { [("index.js", code), ("cfn-response.js", ANSWER_JS)] } else if runtime.starts_with("python") { [("index.py", code), ("cfnresponse.py", ANSWER_PY)] } else { return Err("ZipFile can only be used with Node.js and Python runtimes".into()) };
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(vec![]));
    for (name, text) in files {
        // Without a date, the same code always gives the same file.
        z.start_file(name, zip::write::SimpleFileOptions::default().unix_permissions(0o644)).map_err(|e| e.to_string())?;
        z.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    }
    Ok(B64.encode(z.finish().map_err(|e| e.to_string())?.into_inner()))
}

impl Do<'_> {
    // ---- calling services ----

    fn wrong(&self, service: &str, code: &str, message: &str) -> String {
        format!("{} (Service: {service}; Error Code: {code})", if message.is_empty() { code } else { message })
    }
    async fn json(&self, service: &str, op: &str, input: Value) -> Result<Value> {
        self.cfn.own.json(service, op, self.region, self.account, &input).await.map_err(|(c, m)| self.wrong(service, &c, &m))
    }
    async fn form(&self, service: &str, op: &str, input: Value) -> Result<String> {
        self.cfn.own.form(service, op, self.region, self.account, &input).await.map_err(|(c, m)| self.wrong(service, &c, &m))
    }
    async fn rest(&self, service: &str, method: &str, path: &str, body: Value) -> Result<Value> {
        let headers = [("content-type", "application/json".to_string())];
        let r = self.cfn.own.request(service, self.region, self.account, method, path, &headers, if body.is_null() { String::new() } else { body.to_string() }).await?;
        let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
        if r.status < 300 { return Ok(v) }
        let code = r.headers.get("x-amzn-errortype").and_then(|h| h.to_str().ok()).or(v["__type"].as_str()).unwrap_or("InternalFailure").to_string();
        Err(self.wrong(service, &code, v["message"].as_str().or(v["Message"].as_str()).unwrap_or("")))
    }
    async fn s3(&self, method: &str, path: &str, body: String) -> Result<()> {
        let r = self.cfn.own.request("s3", self.region, self.account, method, path, &[], body).await?;
        if r.status < 300 { return Ok(()) }
        let t = String::from_utf8_lossy(&r.body);
        let v = |k| xml::first(&t, k).unwrap_or_default();
        Err(self.wrong("s3", &if t.is_empty() { r.status.to_string() } else { v("Code") }, &v("Message")))
    }

    fn arn(&self, service: &str, rest: &str) -> String {
        format!("arn:aws:{service}:{}:{}:{rest}", self.region, self.account)
    }
    /// The name that was asked for, the one it already has, or a new one.
    fn name(&self, p: &Value, key: &str, old: Option<&Old>, max: usize) -> String {
        if let Some(n) = p[key].as_str().filter(|n| !n.is_empty()) { return n.into() }
        if let Some(n) = old.and_then(|o| o.attrs["_name"].as_str()) { return n.into() }
        let letters: String = uuid::Uuid::new_v4().simple().to_string()[..12].to_uppercase();
        let base = format!("{}-{}", self.stack, self.logical);
        format!("{}-{letters}", &base[..base.len().min(max - 13)])
    }

    fn stopped(&self) -> bool {
        self.stop.is_some_and(|s| s.load(Relaxed))
    }
    async fn cancelled(&self) {
        while !self.stopped() { tokio::time::sleep(Duration::from_millis(200)).await; }
    }

    /// Changes the tags of a resource that was updated.
    pub async fn retag(&self, m: &Made, p: &Value, old: &Value) -> Result<()> {
        let new = &p["Tags"];
        if old == new || catalog::find(self.kind).is_none_or(|k| !k.takes_tags()) { return Ok(()) }
        let (old, new) = (tag_map(old), tag_map(new));
        let gone: Vec<&String> = old.as_object().unwrap().keys().filter(|k| new[k.as_str()].is_null()).collect();
        let pairs = |k: &str, v: &str| -> Vec<Value> { new.as_object().unwrap().iter().map(|(a, b)| json!({k: a, v: b})).collect() };
        let arn = m.attrs["Arn"].as_str().unwrap_or(&m.id).trim_end_matches(":*").to_string();
        let set = !new.as_object().unwrap().is_empty();
        // The service, its two operations, what it calls the resource, and how it writes tags.
        let (service, on, off, id, name, keys, list) = match self.kind {
            // These set their tags with everything else.
            "AWS::S3::Bucket" => return Ok(()),
            k if k.starts_with("AWS::Lambda::") || k.starts_with("AWS::ApiGateway") => {
                let (service, path) = match k {
                    "AWS::Lambda::EventSourceMapping" => ("lambda", self.arn("lambda", &format!("event-source-mapping:{}", m.id))),
                    k if k.starts_with("AWS::Lambda::") => ("lambda", arn),
                    // API Gateway's ARNs have no account.
                    k => ("apigateway", format!("arn:aws:apigateway:{}::/{}", self.region, match k { "AWS::ApiGateway::RestApi" => format!("restapis/{}", m.id), "AWS::ApiGatewayV2::Api" => format!("apis/{}", m.id), "AWS::ApiGateway::ApiKey" => format!("apikeys/{}", m.id), "AWS::ApiGateway::UsagePlan" => format!("usageplans/{}", m.id), "AWS::ApiGateway::Stage" => format!("restapis/{}/stages/{}", s(p, "RestApiId"), m.id), "AWS::ApiGatewayV2::Stage" => format!("apis/{}/stages/{}", s(p, "ApiId"), m.id), _ => return Ok(()) })),
                };
                let version = match (service, self.kind.contains("V2")) { ("lambda", _) => "/2017-03-31", (_, true) => "/v2", _ => "" };
                let at = format!("{version}/tags/{}", url_part(&path));
                if !gone.is_empty() { self.rest(service, "DELETE", &format!("{at}?{}", gone.iter().map(|k| format!("tagKeys={}", url_part(k))).collect::<Vec<_>>().join("&")), Value::Null).await?; }
                if set { let method = if service == "lambda" || version == "/v2" { "POST" } else { "PUT" }; self.rest(service, method, &at, json!({if service == "lambda" { "Tags" } else { "tags" }: new})).await?; }
                return Ok(());
            }
            "AWS::SQS::Queue" => ("sqs", "TagQueue", "UntagQueue", "QueueUrl", "Tags", "TagKeys", new.clone()),
            "AWS::Logs::LogGroup" => ("logs", "TagResource", "UntagResource", "resourceArn", "tags", "tagKeys", new.clone()),
            "AWS::DynamoDB::Table" | "AWS::DynamoDB::GlobalTable" => ("dynamodb", "TagResource", "UntagResource", "ResourceArn", "Tags", "TagKeys", json!(pairs("Key", "Value"))),
            "AWS::Events::Rule" | "AWS::Events::EventBus" => ("events", "TagResource", "UntagResource", "ResourceARN", "Tags", "TagKeys", json!(pairs("Key", "Value"))),
            "AWS::SecretsManager::Secret" => ("secretsmanager", "TagResource", "UntagResource", "SecretId", "Tags", "TagKeys", json!(pairs("Key", "Value"))),
            "AWS::SSM::Parameter" => ("ssm", "AddTagsToResource", "RemoveTagsFromResource", "ResourceId", "Tags", "TagKeys", json!(pairs("Key", "Value"))),
            "AWS::KMS::Key" => ("kms", "TagResource", "UntagResource", "KeyId", "Tags", "TagKeys", json!(pairs("TagKey", "TagValue"))),
            "AWS::StepFunctions::StateMachine" | "AWS::StepFunctions::Activity" => ("states", "TagResource", "UntagResource", "resourceArn", "tags", "tagKeys", json!(pairs("key", "value"))),
            "AWS::ECS::Cluster" | "AWS::ECS::Service" => ("ecs", "TagResource", "UntagResource", "resourceArn", "tags", "tagKeys", json!(pairs("key", "value"))),
            "AWS::ECR::Repository" => ("ecr", "TagResource", "UntagResource", "resourceArn", "tags", "tagKeys", json!(pairs("Key", "Value"))),
            "AWS::SNS::Topic" => ("sns", "TagResource", "UntagResource", "ResourceArn", "Tags", "TagKeys", json!(pairs("Key", "Value"))),
            "AWS::IAM::Role" => ("iam", "TagRole", "UntagRole", "RoleName", "Tags", "TagKeys", json!(pairs("Key", "Value"))),
            "AWS::IAM::User" => ("iam", "TagUser", "UntagUser", "UserName", "Tags", "TagKeys", json!(pairs("Key", "Value"))),
            k if k.starts_with("AWS::ElasticLoadBalancingV2::") => ("elasticloadbalancing", "AddTags", "RemoveTags", "ResourceArns", "Tags", "TagKeys", json!(pairs("Key", "Value"))),
            _ => return Ok(()),
        };
        let what = match service { "sqs" | "iam" | "ssm" | "secretsmanager" | "kms" => json!(m.id), "elasticloadbalancing" => json!([m.id]), _ => json!(arn) };
        for (op, k, v) in [(off, keys, (!gone.is_empty()).then(|| json!(gone))), (on, name, set.then_some(list))] {
            let Some(v) = v else { continue };
            let mut r = json!({id: what, k: v});
            if service == "ssm" { r["ResourceType"] = json!("Parameter"); }
            if matches!(service, "sns" | "iam" | "elasticloadbalancing") { self.form(service, op, r).await?; } else { self.json(service, op, r).await?; }
        }
        Ok(())
    }

    // ---- creating and changing ----

    /// Makes the resource, or brings the one that exists up to date.
    pub async fn put(&self, given: &Value, old: Option<Old<'_>>) -> Result<Made> {
        if let Some(prefix) = catalog::recorded(self.kind) {
            return Ok(self.record(prefix, given, old.as_ref()));
        }
        if catalog::is_custom(self.kind) {
            let to = given["ServiceToken"].as_str().ok_or("ServiceToken is a required property")?;
            let (how, id, before) = match &old { Some(o) => ("Update", Some(o.id), Some(o.props)), None => ("Create", None, None) };
            return self.custom(how, to, id, given, before).await;
        }
        let p = &typed(given, "");
        let old = old.as_ref();
        let need = |k: &str| p[k].as_str().filter(|v| !v.is_empty()).ok_or_else(|| format!("Properties validation failed for resource {} with message: required key [{k}] not found", self.logical));
        match self.kind {
            "AWS::SQS::Queue" => {
                let fifo = p["FifoQueue"] == true;
                let name = if fifo && p["QueueName"].is_null() { match old { Some(o) => s(o.attrs, "QueueName").into(), None => format!("{}.fifo", self.name(p, "QueueName", None, 75)) } } else { self.name(p, "QueueName", old, 80) };
                let mut a = Map::new();
                for (k, v) in p.as_object().into_iter().flatten().filter(|(k, _)| !matches!(k.as_str(), "QueueName" | "Tags") && !(k.as_str() == "FifoQueue" && !fifo)) {
                    a.insert(k.clone(), if v.is_object() { doc(v) } else { json!(text(v)) });
                }
                let url = format!("{}/{}/{name}", self.cfn.base, self.account);
                match old {
                    None => { self.json("sqs", "CreateQueue", json!({"QueueName": name, "Attributes": a, "tags": tag_map(&p["Tags"])})).await?; }
                    Some(o) => {
                        // What the template no longer mentions goes back to its default.
                        for (k, v) in [("RedrivePolicy", ""), ("RedriveAllowPolicy", ""), ("KmsMasterKeyId", ""), ("DelaySeconds", "0"), ("MaximumMessageSize", "1048576"), ("MessageRetentionPeriod", "345600"), ("ReceiveMessageWaitTimeSeconds", "0"), ("VisibilityTimeout", "30")] {
                            if !o.props[k].is_null() && !a.contains_key(k) { a.insert(k.into(), json!(v)); }
                        }
                        self.json("sqs", "SetQueueAttributes", json!({"QueueUrl": url, "Attributes": a})).await?;
                    }
                }
                made(&url, json!({"Arn": self.arn("sqs", &name), "QueueName": name, "QueueUrl": url, "_name": name}))
            }
            "AWS::SQS::QueuePolicy" => {
                for q in list(&p["Queues"]) { self.json("sqs", "SetQueueAttributes", json!({"QueueUrl": q, "Attributes": {"Policy": doc(&p["PolicyDocument"])}})).await?; }
                self.plain(old)
            }
            "AWS::SNS::Topic" => {
                let fifo = p["FifoTopic"] == true;
                let name = if fifo && p["TopicName"].is_null() { match old { Some(o) => s(o.attrs, "TopicName").into(), None => format!("{}.fifo", self.name(p, "TopicName", None, 250)) } } else { self.name(p, "TopicName", old, 256) };
                let mut a = Map::new();
                for k in ["DisplayName", "FifoTopic", "ContentBasedDeduplication", "KmsMasterKeyId", "SignatureVersion", "TracingConfig", "FifoThroughputScope"] {
                    if let Some(v) = text(&p[k]).filter(|v| k != "FifoTopic" || v == "true") { a.insert(k.into(), json!(v)); }
                }
                let arn = self.arn("sns", &name);
                match old {
                    None => { self.form("sns", "CreateTopic", json!({"Name": name, "Attributes": {"$map": a}, "Tags": words(&p["Tags"])})).await?; }
                    Some(_) => for (k, v) in a.iter().filter(|(k, _)| *k != "FifoTopic") { self.form("sns", "SetTopicAttributes", json!({"TopicArn": arn, "AttributeName": k, "AttributeValue": v})).await?; }
                }
                for x in list(&p["Subscription"]) {
                    if !old.is_some_and(|o| list(&o.props["Subscription"]).any(|y| y == x)) { self.form("sns", "Subscribe", json!({"TopicArn": arn, "Protocol": x["Protocol"], "Endpoint": x["Endpoint"]})).await?; }
                }
                made(&arn, json!({"TopicArn": arn, "TopicName": name, "_name": name}))
            }
            "AWS::SNS::TopicPolicy" => {
                for t in list(&p["Topics"]) { self.form("sns", "SetTopicAttributes", json!({"TopicArn": t, "AttributeName": "Policy", "AttributeValue": doc(&p["PolicyDocument"])})).await?; }
                self.plain(old)
            }
            "AWS::SNS::Subscription" => {
                let mut a = Map::new();
                for k in ["FilterPolicy", "FilterPolicyScope", "RawMessageDelivery", "RedrivePolicy", "DeliveryPolicy", "SubscriptionRoleArn"] {
                    if !p[k].is_null() { a.insert(k.into(), if p[k].is_object() { doc(&p[k]) } else { json!(text(&p[k])) }); }
                }
                let arn = match old {
                    None => {
                        let x = self.form("sns", "Subscribe", json!({"TopicArn": p["TopicArn"], "Protocol": p["Protocol"], "Endpoint": p["Endpoint"], "ReturnSubscriptionArn": true, "Attributes": {"$map": a}})).await?;
                        xml::first(&x, "SubscriptionArn").unwrap_or_default()
                    }
                    Some(o) => {
                        for k in ["FilterPolicy", "RedrivePolicy"] { if !o.props[k].is_null() && !a.contains_key(k) { a.insert(k.into(), json!("{}")); } }
                        for (k, v) in &a { self.form("sns", "SetSubscriptionAttributes", json!({"SubscriptionArn": o.id, "AttributeName": k, "AttributeValue": v})).await?; }
                        o.id.into()
                    }
                };
                made(&arn, json!({"Arn": arn}))
            }
            "AWS::S3::Bucket" => self.bucket(p, old).await,
            "AWS::S3::BucketPolicy" => { self.s3("PUT", &format!("/{}?policy", need("Bucket")?), doc(&p["PolicyDocument"]).as_str().unwrap_or("").into()).await?; made(need("Bucket")?, json!({})) }
            "AWS::DynamoDB::Table" | "AWS::DynamoDB::GlobalTable" => self.table(p, old).await,
            k if k.starts_with("AWS::Lambda::") => self.lambda(p, old).await,
            k if k.starts_with("AWS::IAM::") => self.iam(p, old).await,
            k if k.starts_with("AWS::ApiGateway::") => self.api_one(p, old).await,
            k if k.starts_with("AWS::ApiGatewayV2::") => self.api_two(p, old).await,
            k if k.starts_with("AWS::ECS::") => self.ecs(p, old).await,
            k if k.starts_with("AWS::ElasticLoadBalancingV2::") => self.elb(p, old).await,
            "AWS::Logs::LogGroup" => {
                let name = self.name(p, "LogGroupName", old, 512);
                if old.is_none() { self.json("logs", "CreateLogGroup", json!({"logGroupName": name, "tags": tag_map(&p["Tags"])})).await?; }
                if !p["RetentionInDays"].is_null() { self.json("logs", "PutRetentionPolicy", json!({"logGroupName": name, "retentionInDays": p["RetentionInDays"]})).await?; }
                else if old.is_some_and(|o| !o.props["RetentionInDays"].is_null()) { self.json("logs", "DeleteRetentionPolicy", json!({"logGroupName": name})).await?; }
                made(&name, json!({"Arn": self.arn("logs", &format!("log-group:{name}:*")), "_name": name}))
            }
            "AWS::Logs::LogStream" => { let name = self.name(p, "LogStreamName", old, 512); self.json("logs", "CreateLogStream", json!({"logGroupName": p["LogGroupName"], "logStreamName": name})).await?; made(name, json!({})) }
            "AWS::Events::EventBus" => {
                let name = need("Name")?;
                self.json("events", if old.is_some() { "UpdateEventBus" } else { "CreateEventBus" }, if old.is_some() { some(p, "Name Description") } else { some(&words(p), "Name Description Tags") }).await?;
                made(name, json!({"Arn": self.arn("events", &format!("event-bus/{name}")), "Name": name}))
            }
            "AWS::Events::Rule" => {
                let name = self.name(p, "Name", old, 64);
                let bus = p["EventBusName"].as_str().map(|b| b.rsplit('/').next().unwrap_or(b)).filter(|b| *b != "default");
                let mut r = some(p, "ScheduleExpression State Description RoleArn EventBusName");
                (r["Name"], r["EventPattern"]) = (json!(name), doc(&p["EventPattern"]));
                if old.is_none() { r["Tags"] = words(&p["Tags"]); }
                self.json("events", "PutRule", r).await?;
                let at = |k: &str, v: Value| { let mut x = some(p, "EventBusName"); (x["Rule"], x[k]) = (json!(name), v); x };
                let gone: Vec<_> = old.iter().flat_map(|o| list(&o.props["Targets"])).filter(|t| !list(&p["Targets"]).any(|n| n["Id"] == t["Id"])).map(|t| t["Id"].clone()).collect();
                if !gone.is_empty() { self.json("events", "RemoveTargets", at("Ids", json!(gone))).await?; }
                let targets: Vec<Value> = list(&p["Targets"]).map(|t| { let mut t = t.clone(); if !t["Input"].is_null() { t["Input"] = doc(&t["Input"]); } t }).collect();
                for some in targets.chunks(5) {
                    let r = self.json("events", "PutTargets", at("Targets", json!(some))).await?;
                    if let Some(f) = list(&r["FailedEntries"]).next() { return Err(format!("Target {}: {}", s(f, "TargetId"), s(f, "ErrorMessage"))) }
                }
                let full = bus.map_or(name.clone(), |b| format!("{b}/{name}"));
                made(bus.map_or(name.clone(), |b| format!("{b}|{name}")), json!({"Arn": self.arn("events", &format!("rule/{full}")), "_name": name}))
            }
            "AWS::Events::Archive" => {
                let name = self.name(p, "ArchiveName", old, 48);
                if let Some(o) = old { self.json("events", "DeleteArchive", json!({"ArchiveName": o.id})).await?; }
                self.json("events", "CreateArchive", json!({"ArchiveName": name, "EventSourceArn": p["SourceArn"], "Description": p["Description"].as_str().unwrap_or(""), "EventPattern": doc(&p["EventPattern"]), "RetentionDays": p["RetentionDays"].as_i64().unwrap_or(0)})).await?;
                made(&name, json!({"Arn": self.arn("events", &format!("archive/{name}")), "ArchiveName": name, "_name": name}))
            }
            "AWS::SecretsManager::Secret" => {
                let name = self.name(p, "Name", old, 200);
                let g = &p["GenerateSecretString"];
                let value = if !p["SecretString"].is_null() { p["SecretString"].clone() } else if old.is_some_and(|o| typed(&o.props["GenerateSecretString"], "") == *g) { Value::Null } else {
                    let mut ask = some(g, "PasswordLength ExcludeCharacters ExcludeNumbers ExcludePunctuation ExcludeUppercase ExcludeLowercase IncludeSpace RequireEachIncludedType");
                    if g.is_null() { ask = json!({}); }
                    let made = self.json("secretsmanager", "GetRandomPassword", ask).await?["RandomPassword"].clone();
                    match (g["SecretStringTemplate"].as_str(), g["GenerateStringKey"].as_str()) {
                        (Some(t), Some(k)) => { let mut v: Value = serde_json::from_str(t).map_err(|_| "SecretStringTemplate is not valid JSON")?; v[k] = made; json!(v.to_string()) }
                        _ => made,
                    }
                };
                let mut r = some(p, "Description KmsKeyId");
                if !value.is_null() { r["SecretString"] = value; }
                let v = match old {
                    None => { r["Name"] = json!(name); r["Tags"] = words(&p["Tags"]); self.json("secretsmanager", "CreateSecret", r).await? }
                    Some(o) => { r["SecretId"] = json!(o.id); self.json("secretsmanager", "UpdateSecret", r).await? }
                };
                made(s(&v, "ARN"), json!({"Id": v["ARN"], "_name": name}))
            }
            "AWS::SecretsManager::ResourcePolicy" => { self.json("secretsmanager", "PutResourcePolicy", json!({"SecretId": p["SecretId"], "ResourcePolicy": doc(&p["ResourcePolicy"])})).await?; made(need("SecretId")?, json!({})) }
            "AWS::SecretsManager::RotationSchedule" => {
                let mut r = some(p, "SecretId RotationLambdaARN RotationRules");
                if !p["RotateImmediatelyOnUpdate"].is_null() { r["RotateImmediately"] = p["RotateImmediatelyOnUpdate"].clone(); }
                self.json("secretsmanager", "RotateSecret", r).await?;
                made(need("SecretId")?, json!({}))
            }
            "AWS::SSM::Parameter" => {
                let name = self.name(p, "Name", old, 200);
                let mut r = some(p, "Type Value Description AllowedPattern Tier DataType Policies");
                (r["Name"], r["Overwrite"]) = (json!(name), json!(old.is_some()));
                if old.is_none() { r["Tags"] = tag_map(&p["Tags"]).as_object().unwrap().iter().map(|(k, v)| json!({"Key": k, "Value": v})).collect(); }
                self.json("ssm", "PutParameter", r).await?;
                made(&name, json!({"Type": p["Type"], "Value": p["Value"], "_name": name}))
            }
            "AWS::KMS::Key" => {
                let id = match old {
                    Some(o) => {
                        if p["Description"] != o.props["Description"] { self.json("kms", "UpdateKeyDescription", json!({"KeyId": o.id, "Description": p["Description"].as_str().unwrap_or("")})).await?; }
                        if !p["KeyPolicy"].is_null() { self.json("kms", "PutKeyPolicy", json!({"KeyId": o.id, "PolicyName": "default", "Policy": doc(&p["KeyPolicy"])})).await?; }
                        o.id.to_string()
                    }
                    None => {
                        let mut r = some(p, "Description KeySpec KeyUsage MultiRegion Origin");
                        if !p["KeyPolicy"].is_null() { r["Policy"] = doc(&p["KeyPolicy"]); }
                        r["Tags"] = list(&words(&p["Tags"])).map(|t| json!({"TagKey": t["Key"], "TagValue": t["Value"]})).collect();
                        s(&self.json("kms", "CreateKey", r).await?["KeyMetadata"], "KeyId").into()
                    }
                };
                let was = |k: &str| old.map_or(k == "Enabled", |o| text(&o.props[k]).map_or(k == "Enabled", |v| v == "true"));
                let now = |k: &str| p[k].as_bool().unwrap_or(k == "Enabled");
                for (k, on, off) in [("EnableKeyRotation", "EnableKeyRotation", "DisableKeyRotation"), ("Enabled", "EnableKey", "DisableKey")] {
                    if was(k) != now(k) {
                        let mut r = json!({"KeyId": id});
                        if k == "EnableKeyRotation" && now(k) && !p["RotationPeriodInDays"].is_null() { r["RotationPeriodInDays"] = p["RotationPeriodInDays"].clone(); }
                        self.json("kms", if now(k) { on } else { off }, r).await?;
                    }
                }
                made(&id, json!({"KeyId": id, "Arn": self.arn("kms", &format!("key/{id}"))}))
            }
            "AWS::KMS::Alias" => { self.json("kms", if old.is_some() { "UpdateAlias" } else { "CreateAlias" }, some(p, "AliasName TargetKeyId")).await?; made(need("AliasName")?, json!({})) }
            "AWS::ECR::Repository" => {
                let name = match p["RepositoryName"].as_str() { Some(n) => n.into(), None => self.name(p, "RepositoryName", old, 200).to_lowercase() };
                let mut r = camel(&some(p, "ImageTagMutability ImageScanningConfiguration EncryptionConfiguration"), &[]);
                r["repositoryName"] = json!(name);
                if old.is_none() { r["tags"] = words(&p["Tags"]); self.json("ecr", "CreateRepository", r).await?; }
                else { for (k, op) in [("imageTagMutability", "PutImageTagMutability"), ("imageScanningConfiguration", "PutImageScanningConfiguration")] { if !r[k].is_null() { self.json("ecr", op, r.clone()).await?; } } }
                if !p["LifecyclePolicy"]["LifecyclePolicyText"].is_null() { self.json("ecr", "PutLifecyclePolicy", json!({"repositoryName": name, "lifecyclePolicyText": doc(&p["LifecyclePolicy"]["LifecyclePolicyText"])})).await?; }
                if !p["RepositoryPolicyText"].is_null() { self.json("ecr", "SetRepositoryPolicy", json!({"repositoryName": name, "policyText": doc(&p["RepositoryPolicyText"])})).await?; }
                made(&name, json!({"Arn": self.arn("ecr", &format!("repository/{name}")), "RepositoryUri": format!("{}/{name}", self.cfn.ecr.host), "_name": name}))
            }
            "AWS::StepFunctions::StateMachine" => {
                let name = self.name(p, "StateMachineName", old, 80);
                let mut d = if !p["DefinitionString"].is_null() { doc(&given["DefinitionString"]) } else if !given["Definition"].is_null() { doc(&given["Definition"]) } else {
                    let l = &p["DefinitionS3Location"];
                    json!(self.cfn.object(self.region, self.account, need_in(l, "Bucket")?, need_in(l, "Key")?, l["Version"].as_str()).await?)
                }.as_str().unwrap_or("").to_string();
                for (k, v) in given["DefinitionSubstitutions"].as_object().into_iter().flatten() { d = d.replace(&format!("${{{k}}}"), &text(v).unwrap_or_default()); }
                let mut r = camel(&some(p, "RoleArn LoggingConfiguration TracingConfiguration EncryptionConfiguration"), &[]);
                r["definition"] = json!(d);
                let arn = match old {
                    None => {
                        (r["name"], r["type"], r["tags"]) = (json!(name), json!(p["StateMachineType"].as_str().unwrap_or("STANDARD")), camel(&words(&p["Tags"]), &[]));
                        s(&self.json("states", "CreateStateMachine", r).await?, "stateMachineArn").to_string()
                    }
                    Some(o) => { r["stateMachineArn"] = json!(o.id); self.json("states", "UpdateStateMachine", r).await?; o.id.into() }
                };
                made(&arn, json!({"Arn": arn, "Name": name, "_name": name}))
            }
            "AWS::StepFunctions::Activity" => { let name = need("Name")?; let v = self.json("states", "CreateActivity", json!({"name": name, "tags": camel(&words(&p["Tags"]), &[])})).await?; made(s(&v, "activityArn"), json!({"Arn": v["activityArn"], "Name": name})) }
            "AWS::CloudFormation::Stack" => self.nested(p, old).await,
            "AWS::Events::EventBusPolicy" | "AWS::Logs::ResourcePolicy" => self.plain(old),
            k => Err(format!("The resource type {k} is not implemented by this emulator yet")),
        }
    }

    /// For resources that are only a setting of another one.
    fn plain(&self, old: Option<&Old>) -> Result<Made> {
        made(old.map_or_else(|| self.name(&Value::Null, "", None, 200), |o| o.id.into()), json!({}))
    }

    fn record(&self, prefix: &str, p: &Value, old: Option<&Old>) -> Made {
        let fresh = || { let h = uuid::Uuid::new_v4().simple().to_string(); if prefix.is_empty() { format!("{}-{}-{}", self.stack, self.logical, h[..12].to_uppercase()) } else { format!("{prefix}0{}", &h[..16]) } };
        let named = ["AlarmName", "DashboardName", "FilterName", "PolicyName"].iter().find_map(|k| p[*k].as_str());
        let id = old.map(|o| o.id.to_string()).or(named.map(String::from)).unwrap_or_else(fresh);
        let mut a = old.map_or(json!({}), |o| o.attrs.clone());
        for (k, v) in p.as_object().into_iter().flatten().filter(|(_, v)| v.is_string()) { a[k] = v.clone(); }
        if old.is_none() {
            match self.kind {
                "AWS::EC2::VPC" => (a["VpcId"], a["DefaultSecurityGroup"], a["DefaultNetworkAcl"], a["CidrBlockAssociations"], a["Ipv6CidrBlocks"]) = (json!(id), json!("sg-0default"), json!("acl-0default"), json!([]), json!(["2001:db8::/56"])),
                "AWS::EC2::Subnet" => (a["SubnetId"], a["AvailabilityZone"], a["NetworkAclAssociationId"], a["Ipv6CidrBlocks"]) = (json!(id), json!(p["AvailabilityZone"].as_str().map_or(format!("{}a", self.region), String::from)), json!("aclassoc-0"), json!([])),
                "AWS::EC2::SecurityGroup" => (a["GroupId"], a["Id"]) = (json!(id), json!(id)),
                "AWS::EC2::EIP" => (a["AllocationId"], a["PublicIp"]) = (json!(id), json!("203.0.113.1")),
                k => for f in ["InternetGatewayId", "RouteTableId", "NatGatewayId", "Id"] { if k.ends_with(f.trim_end_matches("Id")) || f == "Id" { a[f] = json!(id); } },
            }
            a["Arn"] = json!(match self.kind { "AWS::CloudWatch::Alarm" | "AWS::CloudWatch::CompositeAlarm" => self.arn("cloudwatch", &format!("alarm:{id}")), _ => self.arn(&self.kind.split("::").nth(1).unwrap_or("").to_lowercase(), &id) });
        }
        // An address stands for itself in references.
        let id = if self.kind == "AWS::EC2::EIP" { s(&a, "PublicIp").into() } else { id };
        Made { id, attrs: a }
    }

    async fn bucket(&self, p: &Value, old: Option<&Old<'_>>) -> Result<Made> {
        let name = match p["BucketName"].as_str() { Some(n) => n.into(), None => self.name(p, "BucketName", old, 63).to_lowercase() };
        if old.is_none() {
            // Creating a bucket twice is allowed in us-east-1, but a template must not take over someone else's.
            if self.s3("HEAD", &format!("/{name}"), String::new()).await.is_ok() { return Err(format!("{name} already exists")) }
            let body = if self.region == "us-east-1" { String::new() } else { format!("<CreateBucketConfiguration><LocationConstraint>{}</LocationConstraint></CreateBucketConfiguration>", self.region) };
            self.s3("PUT", &format!("/{name}"), body).await?;
        }
        let made = Made { id: name.clone(), attrs: json!({"Arn": format!("arn:aws:s3:::{name}"), "DomainName": format!("{name}.s3.amazonaws.com"), "RegionalDomainName": format!("{name}.s3.{}.amazonaws.com", self.region), "DualStackDomainName": format!("{name}.s3.dualstack.{}.amazonaws.com", self.region), "WebsiteURL": format!("http://{name}.s3-website-{}.amazonaws.com", self.region), "_name": name}) };
        if let Err(e) = self.bucket_settings(&name, p, old).await {
            if old.is_none() { let _ = self.s3("DELETE", &format!("/{name}"), String::new()).await; }
            return Err(e);
        }
        Ok(made)
    }

    async fn bucket_settings(&self, name: &str, p: &Value, old: Option<&Old<'_>>) -> Result<()> {
        if let Some(v) = p["VersioningConfiguration"]["Status"].as_str() {
            self.s3("PUT", &format!("/{name}?versioning"), format!("<VersioningConfiguration><Status>{v}</Status></VersioningConfiguration>")).await?;
        } else if old.is_some_and(|o| o.props["VersioningConfiguration"]["Status"] == "Enabled") {
            self.s3("PUT", &format!("/{name}?versioning"), "<VersioningConfiguration><Status>Suspended</Status></VersioningConfiguration>".into()).await?;
        }
        let settings: [(&str, &str, fn(&Value) -> Result<String>); 7] = [
            ("BucketEncryption", "encryption", |v| Ok(format!("<ServerSideEncryptionConfiguration>{}</ServerSideEncryptionConfiguration>", list(&v["ServerSideEncryptionConfiguration"]).map(|r| {
                let d = &r["ServerSideEncryptionByDefault"];
                format!("<Rule>{}{}</Rule>", if d.is_null() { String::new() } else { format!("<ApplyServerSideEncryptionByDefault>{}{}</ApplyServerSideEncryptionByDefault>", tags(d, "SSEAlgorithm"), tags(d, "KMSMasterKeyID")) }, tags(r, "BucketKeyEnabled"))
            }).collect::<String>()))),
            ("CorsConfiguration", "cors", |v| Ok(format!("<CORSConfiguration>{}</CORSConfiguration>", list(&v["CorsRules"]).map(|r| format!("<CORSRule>{}{}{}{}{}{}</CORSRule>", named(r, "Id", "ID"), each(r, "AllowedOrigins", "AllowedOrigin"), each(r, "AllowedMethods", "AllowedMethod"), each(r, "AllowedHeaders", "AllowedHeader"), each(r, "ExposedHeaders", "ExposeHeader"), named(r, "MaxAge", "MaxAgeSeconds"))).collect::<String>()))),
            ("LifecycleConfiguration", "lifecycle", lifecycle),
            ("PublicAccessBlockConfiguration", "publicAccessBlock", |v| Ok(format!("<PublicAccessBlockConfiguration>{}{}{}{}</PublicAccessBlockConfiguration>", tags(v, "BlockPublicAcls"), tags(v, "IgnorePublicAcls"), tags(v, "BlockPublicPolicy"), tags(v, "RestrictPublicBuckets")))),
            ("OwnershipControls", "ownershipControls", |v| Ok(format!("<OwnershipControls>{}</OwnershipControls>", list(&v["Rules"]).map(|r| format!("<Rule>{}</Rule>", tags(r, "ObjectOwnership"))).collect::<String>()))),
            ("Tags", "tagging", |v| Ok(format!("<Tagging><TagSet>{}</TagSet></Tagging>", list(v).map(|t| format!("<Tag>{}{}</Tag>", tags(t, "Key"), tags(t, "Value"))).collect::<String>()))),
            ("NotificationConfiguration", "notification", notifications),
        ];
        for (key, part, build) in settings {
            let empty = p[key].is_null() || p[key].as_array().is_some_and(Vec::is_empty);
            if !empty { self.s3("PUT", &format!("/{name}?{part}"), build(&p[key])?).await?; }
            else if old.is_some_and(|o| !o.props[key].is_null()) {
                if part == "notification" { self.s3("PUT", &format!("/{name}?{part}"), "<NotificationConfiguration/>".into()).await?; } else { self.s3("DELETE", &format!("/{name}?{part}"), String::new()).await?; }
            }
        }
        Ok(())
    }

    async fn table(&self, p: &Value, old: Option<&Old<'_>>) -> Result<Made> {
        let mut p = p.clone();
        if self.kind.ends_with("GlobalTable") {
            let mine: Vec<Value> = list(&p["Replicas"]).cloned().collect();
            if mine.len() > 1 || mine.first().is_some_and(|r| r["Region"] != self.region) { return Err("Copies of a table in other regions are not implemented by this emulator yet".into()) }
            if let Some(r) = mine.first() { for k in ["DeletionProtectionEnabled", "TableClass", "Tags"] { if !r[k].is_null() { p[k] = r[k].clone(); } } }
            // Capacity is never limited here.
            p["BillingMode"] = json!("PAY_PER_REQUEST");
            for i in p["GlobalSecondaryIndexes"].as_array_mut().into_iter().flatten() { i.as_object_mut().unwrap().retain(|k, _| matches!(k.as_str(), "IndexName" | "KeySchema" | "Projection")); }
        }
        let name = self.name(&p, "TableName", old, 255);
        let mut r = some(&p, "KeySchema AttributeDefinitions BillingMode ProvisionedThroughput GlobalSecondaryIndexes LocalSecondaryIndexes DeletionProtectionEnabled TableClass");
        for i in r["GlobalSecondaryIndexes"].as_array_mut().into_iter().flatten() { i.as_object_mut().unwrap().retain(|k, _| matches!(k.as_str(), "IndexName" | "KeySchema" | "Projection" | "ProvisionedThroughput")); }
        let stream = |v: &Value| if v["StreamViewType"].is_null() { json!({"StreamEnabled": false}) } else { json!({"StreamEnabled": true, "StreamViewType": v["StreamViewType"]}) };
        r["TableName"] = json!(name);
        if let Some(o) = old {
            r.as_object_mut().unwrap().retain(|k, _| matches!(k.as_str(), "TableName" | "BillingMode" | "ProvisionedThroughput" | "DeletionProtectionEnabled" | "TableClass"));
            if o.props["DeletionProtectionEnabled"] == true && p["DeletionProtectionEnabled"].is_null() { r["DeletionProtectionEnabled"] = json!(false); }
            if r.as_object().unwrap().len() > 1 { self.json("dynamodb", "UpdateTable", r).await?; }
            if p["StreamSpecification"] != o.props["StreamSpecification"] {
                // The kind of stream cannot be changed while it is on.
                if !o.props["StreamSpecification"].is_null() { self.json("dynamodb", "UpdateTable", json!({"TableName": name, "StreamSpecification": {"StreamEnabled": false}})).await?; }
                if !p["StreamSpecification"].is_null() { self.json("dynamodb", "UpdateTable", json!({"TableName": name, "StreamSpecification": stream(&p["StreamSpecification"])})).await?; }
            }
            let by = |v: &Value, n: &Value| list(&v["GlobalSecondaryIndexes"]).find(|i| i["IndexName"] == *n).map(|i| json!([i["KeySchema"], i["Projection"]]));
            for i in list(&o.props["GlobalSecondaryIndexes"]) {
                if by(&p, &i["IndexName"]) != by(o.props, &i["IndexName"]) { self.json("dynamodb", "UpdateTable", json!({"TableName": name, "GlobalSecondaryIndexUpdates": [{"Delete": {"IndexName": i["IndexName"]}}]})).await?; }
            }
            for i in list(&p["GlobalSecondaryIndexes"]) {
                if by(&p, &i["IndexName"]) != by(o.props, &i["IndexName"]) {
                    let i = some(i, "IndexName KeySchema Projection ProvisionedThroughput");
                    self.json("dynamodb", "UpdateTable", json!({"TableName": name, "AttributeDefinitions": p["AttributeDefinitions"], "GlobalSecondaryIndexUpdates": [{"Create": i}]})).await?;
                }
            }
        } else {
            if !p["StreamSpecification"].is_null() { r["StreamSpecification"] = stream(&p["StreamSpecification"]); }
            if !p["SSESpecification"].is_null() { let x = &p["SSESpecification"]; r["SSESpecification"] = json!({"Enabled": x["SSEEnabled"] == true}); for k in ["SSEType", "KMSMasterKeyId"] { if !x[k].is_null() { r["SSESpecification"][k] = x[k].clone(); } } }
            if list(&p["Tags"]).next().is_some() { r["Tags"] = words(&p["Tags"]); }
            self.json("dynamodb", "CreateTable", r).await?;
        }
        let ttl = |v: &Value| if v["TimeToLiveSpecification"]["Enabled"] == true { v["TimeToLiveSpecification"]["AttributeName"].clone() } else { Value::Null };
        let (new, was) = (ttl(&p), old.map_or(Value::Null, |o| ttl(&typed(o.props, ""))));
        if new != was {
            for (a, on) in [(was, false), (new, true)] { if !a.is_null() { self.json("dynamodb", "UpdateTimeToLive", json!({"TableName": name, "TimeToLiveSpecification": {"AttributeName": a, "Enabled": on}})).await?; } }
        }
        let t = self.json("dynamodb", "DescribeTable", json!({"TableName": name})).await?["Table"].clone();
        let mut a = json!({"Arn": t["TableArn"], "TableId": t["TableId"], "_name": name});
        if !t["LatestStreamArn"].is_null() { a["StreamArn"] = t["LatestStreamArn"].clone(); }
        made(name, a)
    }

    // ---- Lambda ----

    /// Waits until a function can be called or changed. Its runtime may have to be downloaded first.
    async fn ready(&self, function: &str) -> Result<()> {
        let end = now_ms() + 900_000;
        loop {
            let c = self.rest("lambda", "GET", &format!("/2015-03-31/functions/{}/configuration", url_part(function)), Value::Null).await?;
            if c["State"] == "Failed" || c["LastUpdateStatus"] == "Failed" { return Err(format!("The function could not be prepared: {}", s(&c, if c["StateReason"].is_null() { "LastUpdateStatusReason" } else { "StateReason" }))) }
            if c["State"] == "Active" && c["LastUpdateStatus"] == "Successful" { return Ok(()) }
            if now_ms() > end { return Err("The function was not ready after 15 minutes".into()) }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn lambda(&self, p: &Value, old: Option<&Old<'_>>) -> Result<Made> {
        const F: &str = "/2015-03-31/functions";
        let f = p["FunctionName"].as_str().unwrap_or("");
        let at = format!("{F}/{}", url_part(f));
        let q = p["Qualifier"].as_str().map_or(String::new(), |q| format!("?Qualifier={}", url_part(q)));
        match self.kind {
            "AWS::Lambda::Function" => {
                let name = self.name(p, "FunctionName", old, 64);
                let mut code = some(&p["Code"], "S3Bucket S3Key S3ObjectVersion ImageUri");
                if let Some(z) = p["Code"]["ZipFile"].as_str() { code["ZipFile"] = json!(inline(z, s(p, "Runtime"))?); }
                let mut r = some(p, "Role Handler Runtime Description Timeout MemorySize Environment Layers PackageType ImageConfig TracingConfig DeadLetterConfig EphemeralStorage LoggingConfig VpcConfig FileSystemConfigs SnapStart CapacityProviderConfig DurableConfig TenancyConfig CodeSigningConfigArn");
                if !p["KmsKeyArn"].is_null() { r["KMSKeyArn"] = p["KmsKeyArn"].clone(); }
                if !code["ImageUri"].is_null() { r["PackageType"] = json!("Image"); }
                match old {
                    None => {
                        (r["FunctionName"], r["Code"], r["Tags"]) = (json!(name), code, tag_map(&p["Tags"]));
                        if !p["Architectures"].is_null() { r["Architectures"] = p["Architectures"].clone(); }
                        self.rest("lambda", "POST", F, r).await?;
                    }
                    Some(o) => {
                        self.ready(&name).await?;
                        let before = typed(o.props, "");
                        if before["Code"] != p["Code"] || before["Architectures"] != p["Architectures"] {
                            if !p["Architectures"].is_null() { code["Architectures"] = p["Architectures"].clone(); }
                            self.rest("lambda", "PUT", &format!("{F}/{name}/code"), code).await?;
                            self.ready(&name).await?;
                        }
                        r.as_object_mut().unwrap().shift_remove("PackageType");
                        for (k, v) in [("Environment", json!({"Variables": {}})), ("Layers", json!([])), ("Timeout", json!(3)), ("MemorySize", json!(128)), ("Description", json!("")), ("TracingConfig", json!({"Mode": "PassThrough"})), ("DeadLetterConfig", json!({}))] {
                            if r[k].is_null() && !o.props[k].is_null() { r[k] = v; }
                        }
                        self.rest("lambda", "PUT", &format!("{F}/{name}/configuration"), r).await?;
                    }
                }
                self.ready(&name).await?;
                let limit = format!("/2017-10-31/functions/{name}/concurrency");
                if !p["ReservedConcurrentExecutions"].is_null() { self.rest("lambda", "PUT", &limit, some(p, "ReservedConcurrentExecutions")).await?; }
                else if old.is_some_and(|o| !o.props["ReservedConcurrentExecutions"].is_null()) { self.rest("lambda", "DELETE", &limit, Value::Null).await?; }
                made(&name, json!({"Arn": self.arn("lambda", &format!("function:{name}")), "_name": name}))
            }
            "AWS::Lambda::Version" => {
                self.ready(f).await?;
                let v = self.rest("lambda", "POST", &format!("{at}/versions"), some(p, "Description CodeSha256")).await?;
                made(s(&v, "FunctionArn"), json!({"Version": v["Version"], "FunctionArn": v["FunctionArn"]}))
            }
            "AWS::Lambda::Alias" => {
                let mut r = some(p, "Name FunctionVersion Description");
                // Templates list the weights; the API takes a map.
                let w: Map<_, _> = list(&p["RoutingConfig"]["AdditionalVersionWeights"]).map(|w| (s(w, "FunctionVersion").to_string(), json!(text(&w["FunctionWeight"]).and_then(|w| w.parse::<f64>().ok())))).collect();
                r["RoutingConfig"] = json!({"AdditionalVersionWeights": w});
                let v = match old { None => self.rest("lambda", "POST", &format!("{at}/aliases"), r).await?, Some(_) => self.rest("lambda", "PUT", &format!("{at}/aliases/{}", s(p, "Name")), r).await? };
                made(s(&v, "AliasArn"), json!({"AliasArn": v["AliasArn"]}))
            }
            "AWS::Lambda::Permission" => {
                let id = self.name(p, "", None, 100);
                let mut r = some(p, "Action Principal SourceArn SourceAccount FunctionUrlAuthType");
                r["StatementId"] = json!(id);
                self.rest("lambda", "POST", &format!("{at}/policy"), r).await?;
                made(&id, json!({"Id": id}))
            }
            "AWS::Lambda::Url" => {
                let path = format!("/2021-10-31/functions/{}/url{q}", url_part(s(p, "TargetFunctionArn")));
                let u = self.rest("lambda", if old.is_some() { "PUT" } else { "POST" }, &path, some(p, "AuthType Cors InvokeMode")).await?;
                made(s(&u, "FunctionArn"), json!({"FunctionUrl": u["FunctionUrl"], "FunctionArn": u["FunctionArn"]}))
            }
            "AWS::Lambda::EventInvokeConfig" => {
                self.rest("lambda", "PUT", &format!("/2019-09-25/functions/{}/event-invoke-config{q}", url_part(f)), some(p, "MaximumRetryAttempts MaximumEventAgeInSeconds DestinationConfig")).await?;
                self.plain(old)
            }
            "AWS::Lambda::EventSourceMapping" => {
                let mut r = some(p, "FunctionName BatchSize Enabled MaximumBatchingWindowInSeconds FunctionResponseTypes FilterCriteria MaximumRetryAttempts MaximumRecordAgeInSeconds ParallelizationFactor BisectBatchOnFunctionError DestinationConfig ScalingConfig TumblingWindowInSeconds Topics Queues SourceAccessConfigurations SelfManagedEventSource");
                if !p["KmsKeyArn"].is_null() { r["KMSKeyArn"] = p["KmsKeyArn"].clone(); }
                let v = match old {
                    None => { for k in ["EventSourceArn", "StartingPosition"] { if !p[k].is_null() { r[k] = p[k].clone(); } } r["Tags"] = tag_map(&p["Tags"]); self.rest("lambda", "POST", "/2015-03-31/event-source-mappings", r).await? }
                    Some(o) => { if r["FilterCriteria"].is_null() && !o.props["FilterCriteria"].is_null() { r["FilterCriteria"] = json!({"Filters": []}); } self.rest("lambda", "PUT", &format!("/2015-03-31/event-source-mappings/{}", o.id), r).await? }
                };
                made(s(&v, "UUID"), json!({"Id": v["UUID"], "EventSourceMappingArn": v["EventSourceMappingArn"]}))
            }
            "AWS::Lambda::LayerVersion" => {
                let name = self.name(p, "LayerName", None, 140);
                let mut r = some(p, "Description CompatibleRuntimes CompatibleArchitectures LicenseInfo");
                r["Content"] = some(&p["Content"], "S3Bucket S3Key S3ObjectVersion");
                let v = self.rest("lambda", "POST", &format!("/2018-10-31/layers/{}/versions", url_part(&name)), r).await?;
                made(s(&v, "LayerVersionArn"), json!({"LayerVersionArn": v["LayerVersionArn"]}))
            }
            _ => self.plain(old),
        }
    }

    // ---- IAM ----

    async fn iam(&self, p: &Value, old: Option<&Old<'_>>) -> Result<Made> {
        let noun = self.kind.rsplit("::").next().unwrap_or("");
        let before = |k: &str| old.map_or(Value::Null, |o| o.props[k].clone());
        match noun {
            "Role" | "User" | "Group" => {
                let key = format!("{noun}Name");
                let name = self.name(p, &key, old, 64);
                let me = |mut v: Value| { v[&key] = json!(name); v };
                if old.is_none() {
                    let mut r = some(p, "Path Description MaxSessionDuration PermissionsBoundary");
                    if noun == "Role" { r["AssumeRolePolicyDocument"] = doc(&p["AssumeRolePolicyDocument"]); }
                    if noun != "Group" { r["Tags"] = words(&p["Tags"]); }
                    self.form("iam", &format!("Create{noun}"), me(r)).await?;
                } else if noun == "Role" {
                    self.form("iam", "UpdateAssumeRolePolicy", me(json!({"PolicyDocument": doc(&p["AssumeRolePolicyDocument"])}))).await?;
                    self.form("iam", "UpdateRole", me(json!({"Description": p["Description"].as_str().unwrap_or(""), "MaxSessionDuration": p["MaxSessionDuration"].as_i64().unwrap_or(3600)}))).await?;
                }
                let steps = async {
                    for a in list(&before("ManagedPolicyArns")).filter(|a| !list(&p["ManagedPolicyArns"]).any(|n| n == *a)) { self.form("iam", &format!("Detach{noun}Policy"), me(json!({"PolicyArn": a}))).await?; }
                    for a in list(&p["ManagedPolicyArns"]) { self.form("iam", &format!("Attach{noun}Policy"), me(json!({"PolicyArn": a}))).await?; }
                    for x in list(&before("Policies")).filter(|x| !list(&p["Policies"]).any(|n| n["PolicyName"] == x["PolicyName"])) { self.form("iam", &format!("Delete{noun}Policy"), me(json!({"PolicyName": x["PolicyName"]}))).await?; }
                    for x in list(&p["Policies"]) { self.form("iam", &format!("Put{noun}Policy"), me(json!({"PolicyName": x["PolicyName"], "PolicyDocument": doc(&x["PolicyDocument"])}))).await?; }
                    for g in list(&before("Groups")).filter(|g| !list(&p["Groups"]).any(|n| n == *g)) { self.form("iam", "RemoveUserFromGroup", me(json!({"GroupName": g}))).await?; }
                    for g in list(&p["Groups"]) { self.form("iam", "AddUserToGroup", me(json!({"GroupName": g}))).await?; }
                    self.form("iam", &format!("Get{noun}"), me(json!({}))).await
                };
                match steps.await {
                    Ok(x) => made(&name, json!({"Arn": xml::first(&x, "Arn"), "RoleId": xml::first(&x, "RoleId"), "_name": name})),
                    Err(e) => { if old.is_none() { let _ = self.drop_identity(noun, &name).await; } Err(e) }
                }
            }
            "Policy" | "RolePolicy" => {
                let holders = |v: &Value| -> Vec<(&'static str, String)> { [("Role", "Roles"), ("User", "Users"), ("Group", "Groups")].into_iter().flat_map(|(n, k)| list(&v[k]).filter_map(|x| Some((n, x.as_str()?.to_string()))).collect::<Vec<_>>()).chain((noun == "RolePolicy").then(|| ("Role", s(v, "RoleName").to_string()))).collect() };
                let (now, was) = (holders(p), old.map_or(vec![], |o| holders(o.props)));
                for (n, w) in was.iter().filter(|w| !now.contains(w)) { let _ = self.form("iam", &format!("Delete{n}Policy"), json!({format!("{n}Name"): w, "PolicyName": p["PolicyName"]})).await; }
                for (n, w) in &now { self.form("iam", &format!("Put{n}Policy"), json!({format!("{n}Name"): w, "PolicyName": p["PolicyName"], "PolicyDocument": doc(&p["PolicyDocument"])})).await?; }
                made(s(p, "PolicyName"), json!({"Id": p["PolicyName"]}))
            }
            "ManagedPolicy" => {
                let name = self.name(p, "ManagedPolicyName", old, 128);
                let arn = match old {
                    None => {
                        let mut r = some(p, "Path Description");
                        (r["PolicyName"], r["PolicyDocument"]) = (json!(name), doc(&p["PolicyDocument"]));
                        xml::first(&self.form("iam", "CreatePolicy", r).await?, "Arn").unwrap_or_default()
                    }
                    Some(o) => {
                        if p["PolicyDocument"] != o.props["PolicyDocument"] {
                            self.form("iam", "CreatePolicyVersion", json!({"PolicyArn": o.id, "PolicyDocument": doc(&p["PolicyDocument"]), "SetAsDefault": true})).await?;
                            self.old_versions(o.id).await?;
                        }
                        o.id.into()
                    }
                };
                for (n, k) in [("Role", "Roles"), ("User", "Users"), ("Group", "Groups")] {
                    for x in list(&before(k)).filter(|x| !list(&p[k]).any(|n| n == *x)) { let _ = self.form("iam", &format!("Detach{n}Policy"), json!({format!("{n}Name"): x, "PolicyArn": arn})).await; }
                    for x in list(&p[k]) { self.form("iam", &format!("Attach{n}Policy"), json!({format!("{n}Name"): x, "PolicyArn": arn})).await?; }
                }
                made(&arn, json!({"PolicyArn": arn, "_name": name}))
            }
            "InstanceProfile" => {
                let name = self.name(p, "InstanceProfileName", old, 128);
                if old.is_none() { let mut r = some(p, "Path"); r["InstanceProfileName"] = json!(name); self.form("iam", "CreateInstanceProfile", r).await?; }
                for r in list(&before("Roles")) { self.form("iam", "RemoveRoleFromInstanceProfile", json!({"InstanceProfileName": name, "RoleName": r})).await?; }
                for r in list(&p["Roles"]) { self.form("iam", "AddRoleToInstanceProfile", json!({"InstanceProfileName": name, "RoleName": r})).await?; }
                let x = self.form("iam", "GetInstanceProfile", json!({"InstanceProfileName": name})).await?;
                made(&name, json!({"Arn": xml::first(&x, "Arn"), "_name": name}))
            }
            "AccessKey" => {
                let (id, secret) = match old {
                    Some(o) => (o.id.to_string(), o.attrs["SecretAccessKey"].clone()),
                    None => { let x = self.form("iam", "CreateAccessKey", some(p, "UserName")).await?; (xml::first(&x, "AccessKeyId").unwrap_or_default(), json!(xml::first(&x, "SecretAccessKey"))) }
                };
                if let Some(status) = p["Status"].as_str() { self.form("iam", "UpdateAccessKey", json!({"UserName": p["UserName"], "AccessKeyId": id, "Status": status})).await?; }
                made(id, json!({"SecretAccessKey": secret}))
            }
            _ => { for u in list(&p["Users"]) { self.form("iam", "AddUserToGroup", json!({"GroupName": p["GroupName"], "UserName": u})).await?; } self.plain(old) }
        }
    }

    /// Deletes every version of a policy but the one in use.
    async fn old_versions(&self, arn: &str) -> Result<()> {
        let x = self.form("iam", "ListPolicyVersions", json!({"PolicyArn": arn})).await?;
        let gone: Vec<String> = xml::parse(&x).map_err(|e| e.message)?.descendants().filter(|n| n.tag_name().name() == "member" && xml::child(*n, "IsDefaultVersion") == Some("false")).filter_map(|n| xml::child(n, "VersionId").map(String::from)).collect();
        for v in gone { self.form("iam", "DeletePolicyVersion", json!({"PolicyArn": arn, "VersionId": v})).await?; }
        Ok(())
    }

    /// Users, roles and groups cannot be deleted while they hold policies.
    async fn drop_identity(&self, noun: &str, name: &str) -> Result<()> {
        let key = format!("{noun}Name");
        let texts = |x: &str, tag: &str| -> Vec<String> { xml::parse(x).map(|d| d.descendants().filter(|n| n.tag_name().name() == tag).filter_map(|n| n.text().map(String::from)).collect()).unwrap_or_default() };
        let x = self.form("iam", &format!("ListAttached{noun}Policies"), json!({&key: name})).await?;
        for a in texts(&x, "PolicyArn") { self.form("iam", &format!("Detach{noun}Policy"), json!({&key: name, "PolicyArn": a})).await?; }
        let x = self.form("iam", &format!("List{noun}Policies"), json!({&key: name})).await?;
        for a in texts(&x, "member") { self.form("iam", &format!("Delete{noun}Policy"), json!({&key: name, "PolicyName": a})).await?; }
        if noun == "User" { let x = self.form("iam", "ListGroupsForUser", json!({&key: name})).await?; for g in texts(&x, "GroupName") { self.form("iam", "RemoveUserFromGroup", json!({&key: name, "GroupName": g})).await?; } }
        self.form("iam", &format!("Delete{noun}"), json!({&key: name})).await.map(drop)
    }

    // ---- API Gateway ----

    async fn api_one(&self, p: &Value, old: Option<&Old<'_>>) -> Result<Made> {
        let api = format!("/restapis/{}", s(p, "RestApiId"));
        let send = |method: &'static str, path: String, body: Value| async move { self.rest("apigateway", method, &path, body).await };
        let patch = |ops: Vec<Value>| json!({"patchOperations": ops});
        let set = |path: String, v: &Value| match text(v) { Some(t) => json!({"op": "replace", "path": path, "value": t}), None => json!({"op": "remove", "path": path}) };
        match self.kind.rsplit("::").next().unwrap_or("") {
            "RestApi" => {
                let v = match old {
                    None => {
                        let mut r = camel(&some(p, "Description BinaryMediaTypes EndpointConfiguration MinimumCompressionSize DisableExecuteApiEndpoint"), &[]);
                        (r["name"], r["tags"]) = (json!(p["Name"].as_str().unwrap_or(self.logical)), tag_map(&p["Tags"]));
                        if !p["ApiKeySourceType"].is_null() { r["apiKeySource"] = p["ApiKeySourceType"].clone(); }
                        send("POST", "/restapis".into(), r).await?
                    }
                    Some(o) => {
                        let mut ops: Vec<Value> = [("Name", "name"), ("Description", "description"), ("MinimumCompressionSize", "minimumCompressionSize"), ("DisableExecuteApiEndpoint", "disableExecuteApiEndpoint"), ("ApiKeySourceType", "apiKeySource")].iter().filter(|(k, _)| p[*k] != o.props[*k] && !(p[*k].is_null() && *k == "Name")).map(|(k, n)| set(format!("/{n}"), &p[*k])).collect();
                        for (op, from, not) in [("remove", o.props, p), ("add", p, o.props)] { for t in list(&from["BinaryMediaTypes"]).filter(|t| !list(&not["BinaryMediaTypes"]).any(|x| x == *t)) { ops.push(json!({"op": op, "path": format!("/binaryMediaTypes/{}", t.as_str().unwrap_or("").replace('/', "~1"))})); } }
                        send("PATCH", format!("/restapis/{}", o.id), patch(ops)).await?
                    }
                };
                made(s(&v, "id"), json!({"RootResourceId": v["rootResourceId"], "RestApiId": v["id"]}))
            }
            "Resource" => { let v = send("POST", format!("{api}/resources/{}", s(p, "ParentId")), json!({"pathPart": p["PathPart"]})).await?; made(s(&v, "id"), json!({"ResourceId": v["id"]})) }
            "Method" => {
                let at = format!("{api}/resources/{}/methods/{}", s(p, "ResourceId"), s(p, "HttpMethod"));
                if old.is_some() { send("DELETE", at.clone(), Value::Null).await?; }
                let keep = ["RequestParameters", "RequestModels", "RequestTemplates", "ResponseParameters", "ResponseTemplates", "ResponseModels"];
                let mut r = camel(&some(p, "AuthorizationType AuthorizerId ApiKeyRequired RequestParameters RequestModels RequestValidatorId"), &keep);
                if r["authorizationType"].is_null() { r["authorizationType"] = json!("NONE"); }
                send("PUT", at.clone(), r).await?;
                for m in list(&p["MethodResponses"]) { send("PUT", format!("{at}/responses/{}", text(&m["StatusCode"]).unwrap_or_default()), camel(&some(m, "ResponseModels ResponseParameters"), &keep)).await?; }
                let i = &p["Integration"];
                if !i.is_null() {
                    let mut r = camel(&some(i, "Type Uri RequestTemplates RequestParameters PassthroughBehavior TimeoutInMillis Credentials CacheKeyParameters ConnectionType ConnectionId ContentHandling"), &keep);
                    if !i["IntegrationHttpMethod"].is_null() { r["httpMethod"] = i["IntegrationHttpMethod"].clone(); }
                    send("PUT", format!("{at}/integration"), r).await?;
                    for x in list(&i["IntegrationResponses"]) { send("PUT", format!("{at}/integration/responses/{}", text(&x["StatusCode"]).unwrap_or_default()), camel(&some(x, "SelectionPattern ResponseTemplates ResponseParameters ContentHandling"), &keep)).await?; }
                }
                made(format!("{}|{}|{}", s(p, "RestApiId"), s(p, "ResourceId"), s(p, "HttpMethod")), json!({}))
            }
            "Deployment" => { let v = send("POST", format!("{api}/deployments"), camel(&some(p, "Description StageName"), &[])).await?; made(s(&v, "id"), json!({"DeploymentId": v["id"]})) }
            "Stage" => {
                let name = p["StageName"].as_str().unwrap_or("default");
                match old {
                    None => { let mut r = camel(&some(p, "StageName DeploymentId Description Variables TracingEnabled"), &["Variables"]); (r["stageName"], r["tags"]) = (json!(name), tag_map(&p["Tags"])); send("POST", format!("{api}/stages"), r).await?; }
                    Some(o) => {
                        let mut ops: Vec<Value> = [("DeploymentId", "deploymentId"), ("Description", "description"), ("TracingEnabled", "tracingEnabled")].iter().filter(|(k, _)| p[*k] != o.props[*k]).map(|(k, n)| set(format!("/{n}"), &p[*k])).collect();
                        let keys = |v: &Value| v["Variables"].as_object().into_iter().flatten().map(|x| x.0.clone()).collect::<Vec<_>>();
                        for k in keys(p).into_iter().chain(keys(o.props)) { ops.push(set(format!("/variables/{k}"), &p["Variables"][&k])); }
                        send("PATCH", format!("{api}/stages/{name}"), patch(ops)).await?;
                    }
                }
                made(name, json!({}))
            }
            "Authorizer" => { let v = send("POST", format!("{api}/authorizers"), camel(&some(p, "Name Type AuthorizerUri IdentitySource IdentityValidationExpression AuthorizerResultTtlInSeconds"), &[])).await?; made(s(&v, "id"), json!({"AuthorizerId": v["id"]})) }
            "RequestValidator" => { let v = send("POST", format!("{api}/requestvalidators"), camel(&some(p, "Name ValidateRequestBody ValidateRequestParameters"), &[])).await?; made(s(&v, "id"), json!({"RequestValidatorId": v["id"]})) }
            "Model" => {
                let name = p["Name"].as_str().map_or_else(|| format!("{}{}", self.logical, &uuid::Uuid::new_v4().simple().to_string()[..6]), String::from);
                send("POST", format!("{api}/models"), json!({"name": name, "contentType": p["ContentType"].as_str().unwrap_or("application/json"), "description": p["Description"].as_str().unwrap_or(""), "schema": doc(&p["Schema"])})).await?;
                made(name, json!({}))
            }
            "GatewayResponse" => {
                let mut r = camel(&some(p, "ResponseParameters ResponseTemplates"), &["ResponseParameters", "ResponseTemplates"]);
                if let Some(c) = text(&p["StatusCode"]) { r["statusCode"] = json!(c); }
                send("PUT", format!("{api}/gatewayresponses/{}", s(p, "ResponseType")), r).await?;
                made(s(p, "ResponseType"), json!({"Id": p["ResponseType"]}))
            }
            "ApiKey" => {
                let id = match old {
                    None => { let mut r = camel(&some(p, "Description Enabled Value"), &[]); (r["name"], r["tags"]) = (json!(self.name(p, "Name", None, 200)), tag_map(&p["Tags"])); if r["enabled"].is_null() { r["enabled"] = json!(false); } s(&send("POST", "/apikeys".into(), r).await?, "id").to_string() }
                    Some(o) => { send("PATCH", format!("/apikeys/{}", o.id), patch(vec![set("/description".into(), &p["Description"]), set("/enabled".into(), &json!(p["Enabled"] == true))])).await?; o.id.into() }
                };
                made(&id, json!({"APIKeyId": id}))
            }
            "UsagePlan" => {
                let mut r = camel(&some(p, "Description Quota Throttle"), &[]);
                (r["name"], r["apiStages"]) = (json!(self.name(p, "UsagePlanName", None, 200)), list(&p["ApiStages"]).map(|x| json!({"apiId": x["ApiId"], "stage": x["Stage"]})).collect());
                let v = send("POST", "/usageplans".into(), r).await?;
                made(s(&v, "id"), json!({"Id": v["id"]}))
            }
            "UsagePlanKey" => { send("POST", format!("/usageplans/{}/keys", s(p, "UsagePlanId")), camel(&some(p, "KeyId KeyType"), &[])).await?; made(format!("{}:{}", s(p, "KeyId"), s(p, "UsagePlanId")), json!({"Id": p["KeyId"]})) }
            _ => self.plain(old),
        }
    }

    async fn api_two(&self, p: &Value, old: Option<&Old<'_>>) -> Result<Made> {
        let noun = self.kind.rsplit("::").next().unwrap_or("");
        let mut r = p.clone();
        r.as_object_mut().unwrap().retain(|k, _| !matches!(k.as_str(), "ApiId" | "RouteId" | "Tags" | "AccessLogSettings" | "CredentialsArn" | "AuthorizerCredentialsArn" | "IpAddressType" | "FailOnWarnings" | "AccessPolicyId" | "ClientCertificateId"));
        let mut r = camel(&r, &["RequestParameters", "RequestTemplates", "RequestModels", "ResponseModels", "ResponseParameters", "StageVariables", "RouteSettings"]);
        if let Some(o) = p["RouteSettings"].as_object() { r["routeSettings"] = o.iter().map(|(k, v)| (k.clone(), camel(v, &[]))).collect::<Map<_, _>>().into(); }
        if matches!(noun, "Api" | "Stage") && old.is_none() { r["tags"] = tag_map(&p["Tags"]); }
        let (path, id) = match noun { "Api" => ("/v2/apis".to_string(), "apiId"), "RouteResponse" => (format!("/v2/apis/{}/routes/{}/routeresponses", s(p, "ApiId"), s(p, "RouteId")), "routeResponseId"), n => (format!("/v2/apis/{}/{}s", s(p, "ApiId"), n.to_lowercase()), match n { "Route" => "routeId", "Integration" => "integrationId", "Stage" => "stageName", "Authorizer" => "authorizerId", _ => "deploymentId" }) };
        let v = match old {
            Some(o) => { if noun == "Stage" { r.as_object_mut().unwrap().shift_remove("stageName"); } self.rest("apigateway", "PATCH", &format!("{path}/{}", url_part(o.id)), r).await? }
            None => self.rest("apigateway", "POST", &path, r).await?,
        };
        made(s(&v, id), match noun {
            "Api" => json!({"ApiId": v["apiId"], "ApiEndpoint": v["apiEndpoint"]}), "Route" => json!({"RouteId": v[id]}), "Integration" => json!({"IntegrationId": v[id]}),
            "Authorizer" => json!({"AuthorizerId": v[id]}), "Deployment" => json!({"DeploymentId": v[id]}), _ => json!({}),
        })
    }

    // ---- containers and load balancers ----

    async fn ecs(&self, p: &Value, old: Option<&Old<'_>>) -> Result<Made> {
        let keep = ["Options", "DriverOpts", "Labels", "DockerLabels"];
        let mut r = camel(p, &keep);
        r["tags"] = camel(&words(&p["Tags"]), &[]);
        match self.kind {
            "AWS::ECS::Cluster" => {
                let name = self.name(p, "ClusterName", old, 255);
                r["settings"] = r["clusterSettings"].take();
                if list(&p["ClusterSettings"]).next().is_none() { r.as_object_mut().unwrap().shift_remove("settings"); }
                r[if old.is_some() { "cluster" } else { "clusterName" }] = json!(name);
                self.json("ecs", if old.is_some() { "UpdateCluster" } else { "CreateCluster" }, r).await?;
                made(&name, json!({"Arn": self.arn("ecs", &format!("cluster/{name}")), "_name": name}))
            }
            "AWS::ECS::TaskDefinition" => {
                for k in ["cpu", "memory"] { if let Some(t) = text(&r[k]) { r[k] = json!(t); } }
                if r["family"].is_null() { r["family"] = json!(format!("{}{}", self.stack.replace('-', ""), self.logical)); }
                for v in r["volumes"].as_array_mut().into_iter().flatten() {
                    let e = &mut v["efsVolumeConfiguration"];
                    if e.is_object() { e["fileSystemId"] = e["filesystemId"].take(); } else { v.as_object_mut().unwrap().shift_remove("efsVolumeConfiguration"); }
                }
                let v = self.json("ecs", "RegisterTaskDefinition", r).await?;
                let arn = s(&v["taskDefinition"], "taskDefinitionArn");
                made(arn, json!({"TaskDefinitionArn": arn}))
            }
            _ => {
                if !p["VolumeConfigurations"].is_null() { return Err("The ECS setting VolumeConfigurations is not implemented by this emulator yet".into()) }
                for k in ["role", "enableExecuteCommand", "placementConstraints", "placementStrategies", "availabilityZoneRebalancing"] { r.as_object_mut().unwrap().shift_remove(k); }
                let v = match old {
                    None => { r["serviceName"] = json!(self.name(p, "ServiceName", None, 255)); self.json("ecs", "CreateService", r).await? }
                    Some(o) => { r["service"] = json!(o.id); for k in ["serviceName", "launchType", "schedulingStrategy", "deploymentController", "tags"] { r.as_object_mut().unwrap().shift_remove(k); } self.json("ecs", "UpdateService", r).await? }
                };
                let (arn, name) = (s(&v["service"], "serviceArn").to_string(), v["service"]["serviceName"].clone());
                if let Err(e) = self.steady(p, &arn).await {
                    if old.is_none() { let _ = self.json("ecs", "DeleteService", json!({"cluster": p["Cluster"], "service": arn, "force": true})).await; }
                    return Err(e);
                }
                made(&arn, json!({"ServiceArn": arn, "Name": name}))
            }
        }
    }

    /// Waits until a service runs all its tasks, as CloudFormation does.
    async fn steady(&self, p: &Value, arn: &str) -> Result<()> {
        // AWS waits for hours. Ten minutes are plenty on one computer, once the images are here.
        let end = now_ms() + 600_000;
        loop {
            let v = self.json("ecs", "DescribeServices", json!({"cluster": p["Cluster"], "services": [arn]})).await?["services"][0].clone();
            let why = || list(&v["events"]).next().map_or(String::new(), |e| format!(": {}", s(e, "message")));
            if list(&v["deployments"]).any(|d| d["rolloutState"] == "FAILED" && d["status"] == "PRIMARY") { return Err(format!("ECS Deployment Circuit Breaker was triggered{}", why())) }
            if v["runningCount"] == v["desiredCount"] && list(&v["deployments"]).count() == 1 && v["deployments"][0]["rolloutState"] == "COMPLETED" { return Ok(()) }
            if self.stopped() { return Err("Resource creation cancelled".into()) }
            if now_ms() > end { return Err(format!("The service did not become steady within 10 minutes{}", why())) }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn elb(&self, p: &Value, old: Option<&Old<'_>>) -> Result<Made> {
        let noun = self.kind.rsplit("::").next().unwrap_or("");
        let key = match noun { "ListenerRule" => "RuleArn".to_string(), n => format!("{n}Arn") };
        let mut r = p.clone();
        let o = r.as_object_mut().unwrap();
        for k in ["Tags", "Targets", "LoadBalancerAttributes", "TargetGroupAttributes", "IpAddressType", "AlpnPolicy", "ListenerAttributes"] { o.shift_remove(k); }
        if noun == "LoadBalancer" || noun == "TargetGroup" { r["Name"] = json!(self.name(p, "Name", old, 32)); }
        if let Some(o) = old {
            r[&key] = json!(o.id);
            match noun {
                "LoadBalancer" => {
                    if p["SecurityGroups"] != o.props["SecurityGroups"] { self.form("elasticloadbalancing", "SetSecurityGroups", json!({&key: o.id, "SecurityGroups": p["SecurityGroups"]})).await?; }
                    if p["Subnets"] != o.props["Subnets"] { self.form("elasticloadbalancing", "SetSubnets", json!({&key: o.id, "Subnets": p["Subnets"]})).await?; }
                }
                "ListenerRule" => {
                    if text(&p["Priority"]) != text(&o.props["Priority"]) { self.form("elasticloadbalancing", "SetRulePriorities", json!({"RulePriorities": [{"RuleArn": o.id, "Priority": p["Priority"]}]})).await?; }
                    self.form("elasticloadbalancing", "ModifyRule", some(&r, "RuleArn Conditions Actions")).await?;
                }
                n => { self.form("elasticloadbalancing", &format!("Modify{n}"), r.clone()).await?; }
            }
        } else {
            if !p["Tags"].is_null() { r["Tags"] = words(&p["Tags"]); }
            if noun == "TargetGroup" { if r["Port"].is_null() && r["TargetType"] != "lambda" { r["Port"] = json!(80); } if r["Protocol"].is_null() && r["TargetType"] != "lambda" { r["Protocol"] = json!("HTTP"); } }
            if noun == "LoadBalancer" && !p["IpAddressType"].is_null() { r["IpAddressType"] = p["IpAddressType"].clone(); }
        }
        let x = match old {
            Some(_) => String::new(),
            None => self.form("elasticloadbalancing", &format!("Create{}", if noun == "ListenerRule" { "Rule" } else { noun }), r).await?,
        };
        let arn = old.map_or_else(|| xml::first(&x, &key).unwrap_or_default(), |o| o.id.into());
        let after = async {
            for (k, op) in [("LoadBalancerAttributes", "ModifyLoadBalancerAttributes"), ("TargetGroupAttributes", "ModifyTargetGroupAttributes")] {
                if list(&p[k]).next().is_some() { self.form("elasticloadbalancing", op, json!({&key: arn, "Attributes": p[k]})).await?; }
            }
            let gone: Vec<&Value> = old.iter().flat_map(|o| list(&o.props["Targets"])).filter(|t| !list(&p["Targets"]).any(|n| n["Id"] == t["Id"] && text(&n["Port"]) == text(&t["Port"]))).collect();
            if !gone.is_empty() { self.form("elasticloadbalancing", "DeregisterTargets", json!({&key: arn, "Targets": gone})).await?; }
            if list(&p["Targets"]).next().is_some() { self.form("elasticloadbalancing", "RegisterTargets", json!({&key: arn, "Targets": p["Targets"]})).await?; }
            Ok::<_, String>(())
        };
        if let Err(e) = after.await {
            if old.is_none() { let _ = self.form("elasticloadbalancing", &format!("Delete{noun}"), json!({&key: arn})).await; }
            return Err(e);
        }
        let full = arn.split_once(if noun == "LoadBalancer" { ":loadbalancer/" } else { ":" }).map_or("", |a| a.1);
        made(&arn, match noun {
            "LoadBalancer" => {
                let x = self.form("elasticloadbalancing", "DescribeLoadBalancers", json!({"LoadBalancerArns": [arn]})).await?;
                json!({"LoadBalancerArn": arn, "Arn": arn, "DNSName": xml::first(&x, "DNSName"), "CanonicalHostedZoneID": xml::first(&x, "CanonicalHostedZoneId"), "LoadBalancerName": xml::first(&x, "LoadBalancerName"), "LoadBalancerFullName": full, "SecurityGroups": p["SecurityGroups"], "_name": xml::first(&x, "LoadBalancerName")})
            }
            "TargetGroup" => { let name = arn.split('/').nth(1).unwrap_or(""); json!({"TargetGroupArn": arn, "TargetGroupName": name, "TargetGroupFullName": arn.split_once(":targetgroup/").map(|a| format!("targetgroup/{}", a.1)), "LoadBalancerArns": [], "_name": name}) }
            "Listener" => json!({"ListenerArn": arn}),
            _ => json!({"RuleArn": arn, "IsDefault": false}),
        })
    }

    // ---- stacks in stacks, and custom resources ----

    async fn nested(&self, p: &Value, old: Option<&Old<'_>>) -> Result<Made> {
        let ps: Vec<Value> = p["Parameters"].as_object().into_iter().flatten().map(|(k, v)| json!({"ParameterKey": k, "ParameterValue": text(v).unwrap_or_else(|| list(v).filter_map(text).collect::<Vec<_>>().join(","))})).collect();
        let mut r = json!({"TemplateURL": p["TemplateURL"], "Parameters": ps, "Tags": words(&p["Tags"]), "Capabilities": ["CAPABILITY_IAM", "CAPABILITY_NAMED_IAM", "CAPABILITY_AUTO_EXPAND"], "_parent": self.stack_id});
        let id = match old {
            None => { r["StackName"] = json!(self.name(p, "", None, 128)); xml::first(&self.form("cloudformation", "CreateStack", r).await?, "StackId").unwrap_or_default() }
            Some(o) => {
                r["StackName"] = json!(o.id);
                match self.form("cloudformation", "UpdateStack", r).await {
                    // It may be as it should be because it went back by itself.
                    Err(e) if e.contains("No updates are to be performed") => return made(o.id, o.attrs.clone()),
                    Err(e) => return Err(e),
                    Ok(_) => {}
                }
                o.id.into()
            }
        };
        let v = self.finished(&id).await?;
        if !matches!(s(&v, "status"), "CREATE_COMPLETE" | "UPDATE_COMPLETE") {
            if old.is_none() { let _ = self.drop_stack(&id).await; }
            return Err(format!("Embedded stack {id} was not successfully {}: {}", if old.is_none() { "created" } else { "updated" }, s(&v, "reason")));
        }
        let a: Map<_, _> = list(&v["outputs"]).map(|o| (format!("Outputs.{}", s(o, "OutputKey")), o["OutputValue"].clone())).collect();
        made(id, a.into())
    }
    async fn finished(&self, id: &str) -> Result<Value> {
        loop {
            let v = self.cfn.stack(id).ok_or("The embedded stack is gone")?;
            if !s(&v, "status").ends_with("_IN_PROGRESS") { return Ok(v) }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    async fn drop_stack(&self, id: &str) -> Result<()> {
        self.form("cloudformation", "DeleteStack", json!({"StackName": id})).await?;
        let v = self.finished(id).await?;
        if v["status"] == "DELETE_COMPLETE" { Ok(()) } else { Err(format!("Embedded stack {id} was not successfully deleted: {}", s(&v, "reason"))) }
    }

    /// Asks a function, or whoever listens to a topic, and waits for the answer at a one-time address.
    async fn custom(&self, how: &str, to: &str, id: Option<&str>, p: &Value, before: Option<&Value>) -> Result<Made> {
        let request = uuid::Uuid::new_v4().to_string();
        let (tell, mut told) = tokio::sync::oneshot::channel();
        let host = self.cfn.containers.link().await?.host;
        let (host, port) = if to.contains(":sns:") { ("127.0.0.1".to_string(), self.cfn.base.rsplit(':').next().unwrap_or("4566").to_string()) } else { (host, self.cfn.containers.port.to_string()) };
        let mut e = json!({"RequestType": how, "ServiceToken": to, "ResponseURL": format!("http://{host}:{port}/_cfn-response/{request}"), "StackId": self.stack_id, "RequestId": request, "LogicalResourceId": self.logical, "ResourceType": self.kind, "ResourceProperties": words(p)});
        if let Some(i) = id { e["PhysicalResourceId"] = json!(i); }
        if let Some(b) = before { e["OldResourceProperties"] = words(b); }
        self.cfn.waiting().insert(request.clone(), tell);
        let limit = Duration::from_secs(text(&p["ServiceTimeout"]).and_then(|t| t.parse().ok()).unwrap_or(3600));
        let ask = async {
            if to.contains(":sns:") {
                self.form("sns", "Publish", json!({"TopicArn": to, "Subject": "AWS CloudFormation custom resource request", "Message": e.to_string()})).await?;
            } else {
                self.ready(to).await?;
                let r = self.cfn.own.request("lambda", self.region, self.account, "POST", &format!("/2015-03-31/functions/{}/invocations", url_part(to)), &[], e.to_string()).await?;
                if r.status >= 300 || r.headers.contains_key("x-amz-function-error") {
                    let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
                    // It may have answered before it failed. AWS would wait an hour for an answer that cannot come.
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    return Err(format!("The function {to} failed: {}", v["errorMessage"].as_str().or(v["message"].as_str()).or(v["Message"].as_str()).unwrap_or("no reason was given")));
                }
            }
            Ok::<(), String>(())
        };
        let work = async {
            tokio::select! {
                biased;
                r = &mut told => return r.map_err(|_| "No answer came".to_string()),
                r = ask => r?,
                () = self.cancelled() => return Err("Resource creation cancelled".into()),
            }
            let r = tokio::select! { () = self.cancelled() => return Err("Resource creation cancelled".into()), r = told => r };
            r.map_err(|_| "No answer came".to_string())
        };
        let r = tokio::time::timeout(limit, work).await;
        self.cfn.waiting().remove(&request);
        let r = r.map_err(|_| format!("CloudFormation did not receive a response from your Custom Resource. Please check your logs for requestId [{request}]."))??;
        if r["Status"] != "SUCCESS" { return Err(format!("Received response status [FAILED] from custom resource. Message returned: {} (RequestId: {request})", s(&r, "Reason"))) }
        made(r["PhysicalResourceId"].as_str().or(id).ok_or("Invalid PhysicalResourceId")?, if r["Data"].is_object() { r["Data"].clone() } else { json!({}) })
    }

    // ---- deleting ----

    pub async fn delete(&self, id: &str, p: &Value) -> Result<()> {
        match self.remove(id, p).await {
            // Something that is gone already does not need deleting.
            Err(e) if ["NoSuchEntity", "NotFound", "ResourceNotFound", "NoSuchBucket", "NonExistentQueue", "QueueDoesNotExist", "ParameterNotFound", "404)"].iter().any(|c| e.contains(c)) => Ok(()),
            r => r,
        }
    }

    async fn remove(&self, id: &str, p: &Value) -> Result<()> {
        if catalog::recorded(self.kind).is_some() { return Ok(()) }
        if catalog::is_custom(self.kind) { return self.custom("Delete", s(p, "ServiceToken"), Some(id), p, None).await.map(drop) }
        let api = format!("/restapis/{}", s(p, "RestApiId"));
        let two = format!("/v2/apis/{}", s(p, "ApiId"));
        let f = |v: &'static str, k: &str| format!("/{v}/functions/{}", url_part(s(p, k)));
        let q = p["Qualifier"].as_str().map_or(String::new(), |q| format!("?Qualifier={}", url_part(q)));
        let tail = |s: &str| s.rsplit(['/', '|']).next().unwrap_or("").to_string();
        // Settings disappear with what they belong to, so problems there do not matter.
        let quiet = |r: Result<()>| { let _ = r; Ok(()) };
        let json = |service: &'static str, op: &'static str, v: Value| async move { self.json(service, op, v).await.map(drop) };
        let form = |service: &'static str, op: &'static str, v: Value| async move { self.form(service, op, v).await.map(drop) };
        let rest = |service: &'static str, path: String| async move { self.rest(service, "DELETE", &path, Value::Null).await.map(drop) };
        match self.kind {
            "AWS::SQS::Queue" => json("sqs", "DeleteQueue", json!({"QueueUrl": id})).await,
            "AWS::SQS::QueuePolicy" => { for x in list(&p["Queues"]) { let _ = self.json("sqs", "SetQueueAttributes", json!({"QueueUrl": x, "Attributes": {"Policy": ""}})).await; } Ok(()) }
            "AWS::SNS::Topic" => form("sns", "DeleteTopic", json!({"TopicArn": id})).await,
            "AWS::SNS::Subscription" => form("sns", "Unsubscribe", json!({"SubscriptionArn": id})).await,
            "AWS::S3::Bucket" => self.s3("DELETE", &format!("/{id}"), String::new()).await,
            "AWS::S3::BucketPolicy" => self.s3("DELETE", &format!("/{id}?policy"), String::new()).await,
            "AWS::DynamoDB::Table" | "AWS::DynamoDB::GlobalTable" => json("dynamodb", "DeleteTable", json!({"TableName": id})).await,
            "AWS::Lambda::Function" => rest("lambda", format!("/2015-03-31/functions/{id}")).await,
            "AWS::Lambda::Version" => quiet(rest("lambda", format!("{}?Qualifier={}", f("2015-03-31", "FunctionName"), id.rsplit(':').next().unwrap_or(""))).await),
            "AWS::Lambda::Alias" => rest("lambda", format!("{}/aliases/{}", f("2015-03-31", "FunctionName"), s(p, "Name"))).await,
            "AWS::Lambda::Permission" => rest("lambda", format!("{}/policy/{id}", f("2015-03-31", "FunctionName"))).await,
            "AWS::Lambda::Url" => rest("lambda", format!("{}/url{q}", f("2021-10-31", "TargetFunctionArn"))).await,
            "AWS::Lambda::EventInvokeConfig" => rest("lambda", format!("{}/event-invoke-config{q}", f("2019-09-25", "FunctionName"))).await,
            "AWS::Lambda::EventSourceMapping" => rest("lambda", format!("/2015-03-31/event-source-mappings/{id}")).await,
            "AWS::Lambda::LayerVersion" => { let (l, n) = id.rsplit_once(':').unwrap_or((id, "")); rest("lambda", format!("/2018-10-31/layers/{}/versions/{n}", url_part(l.rsplit(':').next().unwrap_or("")))).await }
            "AWS::IAM::Role" => self.drop_identity("Role", id).await,
            "AWS::IAM::User" => self.drop_identity("User", id).await,
            "AWS::IAM::Group" => self.drop_identity("Group", id).await,
            "AWS::IAM::Policy" => { for (n, k) in [("Role", "Roles"), ("User", "Users"), ("Group", "Groups")] { for x in list(&p[k]) { let _ = self.form("iam", &format!("Delete{n}Policy"), json!({format!("{n}Name"): x, "PolicyName": p["PolicyName"]})).await; } } Ok(()) }
            "AWS::IAM::RolePolicy" => form("iam", "DeleteRolePolicy", json!({"RoleName": p["RoleName"], "PolicyName": p["PolicyName"]})).await,
            "AWS::IAM::ManagedPolicy" => {
                for (n, k) in [("Role", "Roles"), ("User", "Users"), ("Group", "Groups")] { for x in list(&p[k]) { let _ = self.form("iam", &format!("Detach{n}Policy"), json!({format!("{n}Name"): x, "PolicyArn": id})).await; } }
                self.old_versions(id).await?;
                form("iam", "DeletePolicy", json!({"PolicyArn": id})).await
            }
            "AWS::IAM::InstanceProfile" => { for r in list(&p["Roles"]) { let _ = self.form("iam", "RemoveRoleFromInstanceProfile", json!({"InstanceProfileName": id, "RoleName": r})).await; } form("iam", "DeleteInstanceProfile", json!({"InstanceProfileName": id})).await }
            "AWS::IAM::AccessKey" => form("iam", "DeleteAccessKey", json!({"UserName": p["UserName"], "AccessKeyId": id})).await,
            "AWS::IAM::UserToGroupAddition" => { for u in list(&p["Users"]) { let _ = self.form("iam", "RemoveUserFromGroup", json!({"GroupName": p["GroupName"], "UserName": u})).await; } Ok(()) }
            "AWS::Logs::LogGroup" => json("logs", "DeleteLogGroup", json!({"logGroupName": id})).await,
            "AWS::Logs::LogStream" => json("logs", "DeleteLogStream", json!({"logGroupName": p["LogGroupName"], "logStreamName": id})).await,
            "AWS::Events::EventBus" => json("events", "DeleteEventBus", json!({"Name": id})).await,
            "AWS::Events::Archive" => json("events", "DeleteArchive", json!({"ArchiveName": id})).await,
            "AWS::Events::Rule" => {
                let mut x = some(p, "EventBusName");
                (x["Rule"], x["Ids"]) = (json!(tail(id)), list(&p["Targets"]).map(|t| t["Id"].clone()).collect());
                if list(&x["Ids"]).next().is_some() { self.json("events", "RemoveTargets", x.clone()).await?; }
                x["Name"] = x["Rule"].take();
                json("events", "DeleteRule", some(&x, "Name EventBusName")).await
            }
            "AWS::SecretsManager::Secret" => json("secretsmanager", "DeleteSecret", json!({"SecretId": id, "ForceDeleteWithoutRecovery": true})).await,
            "AWS::SecretsManager::ResourcePolicy" => json("secretsmanager", "DeleteResourcePolicy", json!({"SecretId": id})).await,
            "AWS::SecretsManager::RotationSchedule" => json("secretsmanager", "CancelRotateSecret", json!({"SecretId": id})).await,
            "AWS::SSM::Parameter" => json("ssm", "DeleteParameter", json!({"Name": id})).await,
            "AWS::KMS::Key" => json("kms", "ScheduleKeyDeletion", json!({"KeyId": id, "PendingWindowInDays": typed(p, "")["PendingWindowInDays"].as_i64().unwrap_or(30)})).await,
            "AWS::KMS::Alias" => json("kms", "DeleteAlias", json!({"AliasName": id})).await,
            "AWS::ECR::Repository" => json("ecr", "DeleteRepository", json!({"repositoryName": id, "force": typed(p, "")["EmptyOnDelete"] == true})).await,
            "AWS::StepFunctions::StateMachine" => json("states", "DeleteStateMachine", json!({"stateMachineArn": id})).await,
            "AWS::StepFunctions::Activity" => json("states", "DeleteActivity", json!({"activityArn": id})).await,
            "AWS::ApiGateway::RestApi" => rest("apigateway", format!("/restapis/{id}")).await,
            "AWS::ApiGateway::Resource" => rest("apigateway", format!("{api}/resources/{id}")).await,
            "AWS::ApiGateway::Method" => rest("apigateway", format!("{api}/resources/{}/methods/{}", s(p, "ResourceId"), s(p, "HttpMethod"))).await,
            "AWS::ApiGateway::Deployment" => {
                // A stage that this deployment made goes with it.
                if let Some(n) = p["StageName"].as_str() { let _ = rest("apigateway", format!("{api}/stages/{n}")).await; }
                rest("apigateway", format!("{api}/deployments/{id}")).await
            }
            "AWS::ApiGateway::Stage" => rest("apigateway", format!("{api}/stages/{id}")).await,
            "AWS::ApiGateway::Authorizer" => rest("apigateway", format!("{api}/authorizers/{id}")).await,
            "AWS::ApiGateway::RequestValidator" => rest("apigateway", format!("{api}/requestvalidators/{id}")).await,
            "AWS::ApiGateway::Model" => rest("apigateway", format!("{api}/models/{id}")).await,
            "AWS::ApiGateway::GatewayResponse" => rest("apigateway", format!("{api}/gatewayresponses/{id}")).await,
            "AWS::ApiGateway::ApiKey" => rest("apigateway", format!("/apikeys/{id}")).await,
            "AWS::ApiGateway::UsagePlan" => rest("apigateway", format!("/usageplans/{id}")).await,
            "AWS::ApiGateway::UsagePlanKey" => rest("apigateway", format!("/usageplans/{}/keys/{}", s(p, "UsagePlanId"), s(p, "KeyId"))).await,
            "AWS::ApiGatewayV2::Api" => rest("apigateway", format!("/v2/apis/{id}")).await,
            "AWS::ApiGatewayV2::RouteResponse" => rest("apigateway", format!("{two}/routes/{}/routeresponses/{id}", s(p, "RouteId"))).await,
            k if k.starts_with("AWS::ApiGatewayV2::") => rest("apigateway", format!("{two}/{}s/{}", k[19..].to_lowercase(), url_part(id))).await,
            "AWS::ECS::Cluster" => json("ecs", "DeleteCluster", json!({"cluster": id})).await,
            "AWS::ECS::TaskDefinition" => json("ecs", "DeregisterTaskDefinition", json!({"taskDefinition": id})).await,
            "AWS::ECS::Service" => {
                self.json("ecs", "DeleteService", json!({"cluster": p["Cluster"], "service": id, "force": true})).await?;
                // The cluster cannot go while tasks still run in it.
                for _ in 0..700 {
                    let v = self.json("ecs", "DescribeServices", json!({"cluster": p["Cluster"], "services": [id]})).await?;
                    if v["services"][0]["runningCount"].as_i64().unwrap_or(0) == 0 && v["services"][0]["status"] != "DRAINING" { break }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Ok(())
            }
            "AWS::ElasticLoadBalancingV2::LoadBalancer" => form("elasticloadbalancing", "DeleteLoadBalancer", json!({"LoadBalancerArn": id})).await,
            "AWS::ElasticLoadBalancingV2::TargetGroup" => form("elasticloadbalancing", "DeleteTargetGroup", json!({"TargetGroupArn": id})).await,
            "AWS::ElasticLoadBalancingV2::Listener" => form("elasticloadbalancing", "DeleteListener", json!({"ListenerArn": id})).await,
            "AWS::ElasticLoadBalancingV2::ListenerRule" => form("elasticloadbalancing", "DeleteRule", json!({"RuleArn": id})).await,
            "AWS::CloudFormation::Stack" => if self.cfn.stack(id).is_some_and(|v| v["status"] != "DELETE_COMPLETE") { self.drop_stack(id).await } else { Ok(()) },
            _ => Ok(()),
        }
    }
}

fn need_in<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().ok_or_else(|| format!("required key [{k}] not found"))
}

// ---- S3's settings, as the XML its API takes ----

fn named(v: &Value, k: &str, tag: &str) -> String {
    text(&v[k]).map_or(String::new(), |t| xml::tag(tag, t))
}
fn tags(v: &Value, k: &str) -> String {
    named(v, k, k)
}
fn each(v: &Value, k: &str, tag: &str) -> String {
    list(&v[k]).filter_map(text).map(|t| xml::tag(tag, t)).collect()
}

fn lifecycle(v: &Value) -> Result<String> {
    let mut out = String::new();
    for r in list(&v["Rules"]) {
        let mut parts = vec![named(r, "Prefix", "Prefix")];
        parts.extend(list(&r["TagFilters"]).map(|t| format!("<Tag>{}{}</Tag>", tags(t, "Key"), tags(t, "Value"))));
        parts.extend(["ObjectSizeGreaterThan", "ObjectSizeLessThan"].map(|k| tags(r, k)));
        parts.retain(|p| !p.is_empty());
        let filter = if parts.len() > 1 { format!("<And>{}</And>", parts.concat()) } else { parts.concat() };
        let expire = [named(r, "ExpirationInDays", "Days"), named(r, "ExpirationDate", "Date"), tags(r, "ExpiredObjectDeleteMarker")].concat();
        let old = if r["NoncurrentVersionExpiration"].is_null() { named(r, "NoncurrentVersionExpirationInDays", "NoncurrentDays") } else { format!("{}{}", tags(&r["NoncurrentVersionExpiration"], "NoncurrentDays"), tags(&r["NoncurrentVersionExpiration"], "NewerNoncurrentVersions")) };
        let wrap = |t: &str, s: String| if s.is_empty() { s } else { format!("<{t}>{s}</{t}>") };
        out += &format!("<Rule>{}<Filter>{filter}</Filter>{}{}{}{}{}{}</Rule>", named(r, "Id", "ID"), tags(r, "Status"), wrap("Expiration", expire), wrap("NoncurrentVersionExpiration", old), wrap("AbortIncompleteMultipartUpload", tags(&r["AbortIncompleteMultipartUpload"], "DaysAfterInitiation")),
            list(&r["Transitions"]).map(|t| format!("<Transition>{}{}{}</Transition>", named(t, "TransitionInDays", "Days"), named(t, "TransitionDate", "Date"), tags(t, "StorageClass"))).collect::<String>(),
            list(&r["NoncurrentVersionTransitions"]).map(|t| format!("<NoncurrentVersionTransition>{}{}{}</NoncurrentVersionTransition>", named(t, "TransitionInDays", "NoncurrentDays"), tags(t, "StorageClass"), tags(t, "NewerNoncurrentVersions"))).collect::<String>());
    }
    Ok(format!("<LifecycleConfiguration>{out}</LifecycleConfiguration>"))
}

fn notifications(v: &Value) -> Result<String> {
    let mut out = String::new();
    for (key, name, to, tag) in [("QueueConfigurations", "QueueConfiguration", "Queue", "Queue"), ("TopicConfigurations", "TopicConfiguration", "Topic", "Topic"), ("LambdaConfigurations", "CloudFunctionConfiguration", "Function", "CloudFunction")] {
        for c in list(&v[key]) {
            let rules: String = list(&c["Filter"]["S3Key"]["Rules"]).map(|r| format!("<FilterRule>{}{}</FilterRule>", tags(r, "Name"), tags(r, "Value"))).collect();
            out += &format!("<{name}><Id>{}</Id>{}{}{}</{name}>", uuid::Uuid::new_v4().simple(), named(c, to, tag), tags(c, "Event"), if rules.is_empty() { rules } else { format!("<Filter><S3Key>{rules}</S3Key></Filter>") });
        }
    }
    if !v["EventBridgeConfiguration"].is_null() && v["EventBridgeConfiguration"]["EventBridgeEnabled"] != false { out += "<EventBridgeConfiguration/>"; }
    Ok(format!("<NotificationConfiguration>{out}</NotificationConfiguration>"))
}

/// Where a template's address points, if it is an object in S3.
pub fn s3_place(url: &str) -> Option<(String, String, Option<String>)> {
    let u = reqwest::Url::parse(url).ok()?;
    let host = u.host_str()?;
    let path = crate::util::url_decode(u.path().trim_start_matches('/'))?;
    let version = u.query_pairs().find(|q| q.0 == "versionId").map(|q| q.1.into_owned());
    // The bucket comes first in the host name, or else in the path.
    let bucket = host.split_once(".s3.").or(host.split_once(".s3-")).map(|h| h.0.to_string());
    let local = host == "localhost" || host.ends_with(".localhost") || host.ends_with(".internal") || !host.contains('.') || host.parse::<std::net::IpAddr>().is_ok();
    if !local && !host.ends_with(".amazonaws.com") { return None }
    let (b, k) = match bucket { Some(b) => (b, path), None => path.split_once('/').map(|(a, b)| (a.to_string(), b.to_string()))? };
    (!b.is_empty() && !k.is_empty()).then_some((b, k, version))
}

/// The path of an object for a request.
pub fn object_path(bucket: &str, key: &str, version: Option<&str>) -> String {
    format!("/{bucket}/{}{}", url_encode(key), version.map_or(String::new(), |v| format!("?versionId={v}")))
}


#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_and_types() {
        assert_eq!(["EFSVolumeConfiguration", "AwsvpcConfiguration", "IAM", "Cpu"].map(lower), ["efsVolumeConfiguration", "awsvpcConfiguration", "iam", "cpu"]);
        assert_eq!(camel(&json!({"LogConfiguration": {"Options": {"Awslogs-Group": "g"}}}), &["Options"]), json!({"logConfiguration": {"options": {"Awslogs-Group": "g"}}}));
        assert_eq!(typed(&json!({"Timeout": "5", "Enabled": "true", "Environment": {"Variables": {"A": 1, "B": true}}, "Port": "x"}), ""), json!({"Timeout": 5, "Enabled": true, "Environment": {"Variables": {"A": "1", "B": "true"}}, "Port": "x"}));
    }
    #[test]
    fn template_addresses() {
        let at = |u: &str| s3_place(u).map(|p| format!("{} {}", p.0, p.1));
        assert_eq!(at("https://b-1.s3.us-east-1.amazonaws.com/a/t.json").unwrap(), "b-1 a/t.json");
        assert_eq!(at("https://s3.us-east-1.amazonaws.com/b-1/a/t.json").unwrap(), "b-1 a/t.json");
        assert_eq!(at("http://127.0.0.1:4566/b/t%20x.json").unwrap(), "b t x.json");
        assert_eq!(at("http://b.s3.localhost:4566/t.json").unwrap(), "b t.json");
        assert_eq!(at("https://example.com/b/t.json"), None);
    }
    #[test]
    fn lifecycle_rules() {
        let x = lifecycle(&json!({"Rules": [{"Id": "a", "Status": "Enabled", "Prefix": "p/", "ExpirationInDays": 3, "NoncurrentVersionExpiration": {"NoncurrentDays": 1}}]})).unwrap();
        assert_eq!(x, "<LifecycleConfiguration><Rule><ID>a</ID><Filter><Prefix>p/</Prefix></Filter><Status>Enabled</Status><Expiration><Days>3</Days></Expiration><NoncurrentVersionExpiration><NoncurrentDays>1</NoncurrentDays></NoncurrentVersionExpiration></Rule></LifecycleConfiguration>");
    }
}
