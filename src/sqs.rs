//! SQS: standard and FIFO queues. Messages are kept on disk, so they survive a restart.
use crate::{
    Scope, awsjson,
    error::{AwsError, Result, err},
    kv::Kv,
    util::{iso, now_ms},
};
use axum::{body::Body, http::{Request, Response}};
use base64::{Engine, prelude::BASE64_STANDARD as B64};
use md5::{Digest, Md5};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::{
    collections::HashSet,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

const KIND: &str = "sqs-queue";
const TASK: &str = "sqs-move-task";
const MAX_BYTES: usize = 1 << 20;
const DEDUP_MS: i64 = 300_000;

/// name, default, smallest, largest
const NUMBERS: &[(&str, i64, i64, i64)] = &[
    ("DelaySeconds", 0, 0, 900),
    ("MaximumMessageSize", MAX_BYTES as i64, 1024, MAX_BYTES as i64),
    ("MessageRetentionPeriod", 345_600, 60, 1_209_600),
    ("ReceiveMessageWaitTimeSeconds", 0, 0, 20),
    ("VisibilityTimeout", 30, 0, 43_200),
];
const FIFO_ONLY: &[&str] = &["FifoQueue", "ContentBasedDeduplication", "DeduplicationScope", "FifoThroughputLimit"];
const OTHER: &[&str] = &["Policy", "RedrivePolicy", "RedriveAllowPolicy", "KmsMasterKeyId", "KmsDataKeyReusePeriodSeconds", "SqsManagedSseEnabled"];

pub struct Sqs {
    kv: Arc<Kv>,
    db: Mutex<Connection>,
    /// Held while a queue's settings are read, changed and saved, so that no change is lost.
    settings: Mutex<()>,
    /// Wakes long polls when something may have become available.
    wake: tokio::sync::Notify,
}

#[derive(Default)]
pub struct Outgoing<'a> {
    pub body: &'a str,
    pub delay: Option<i64>,
    pub attributes: Option<&'a Value>,
    pub system: Option<&'a Value>,
    pub group: Option<&'a str>,
    pub dedup: Option<&'a str>,
}

struct Message {
    seq: i64,
    id: String,
    body: String,
    attributes: Value,
    trace: Option<String>,
    sent: i64,
    receives: i64,
    first_received: Option<i64>,
    group: Option<String>,
    dedup: Option<String>,
    dlq_source: Option<String>,
    receipt: Option<String>,
    visible_at: i64,
}

const COLUMNS: &str = "seq,id,body,attributes,trace,sent,receives,first_received,grp,dedup,dlq_source,receipt,visible_at";

fn row(r: &rusqlite::Row) -> rusqlite::Result<Message> {
    Ok(Message {
        seq: r.get(0)?, id: r.get(1)?, body: r.get(2)?, attributes: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
        trace: r.get(4)?, sent: r.get(5)?, receives: r.get(6)?, first_received: r.get(7)?, group: r.get(8)?, dedup: r.get(9)?,
        dlq_source: r.get(10)?, receipt: r.get(11)?, visible_at: r.get(12)?,
    })
}

fn bad_value(name: &str, value: impl std::fmt::Display, why: &str) -> AwsError {
    AwsError::new(400, "InvalidParameterValue", format!("Value {value} for parameter {name} is invalid. Reason: {why}"))
}
fn no_queue() -> AwsError {
    AwsError::new(400, "QueueDoesNotExist", "The specified queue does not exist.")
}
fn need<'a>(v: &'a Value, name: &str) -> Result<&'a str> {
    v[name].as_str().filter(|s| !s.is_empty()).ok_or_else(|| AwsError::new(400, "MissingParameter", format!("The request must contain the parameter {name}.")))
}
fn md5_hex(b: &[u8]) -> String {
    hex::encode(Md5::digest(b))
}
fn sequence(seq: i64) -> String {
    (18_849_496_460_467_696_128u128 + seq as u128 * 256).to_string()
}
fn attribute<'a>(q: &'a Value, name: &str) -> Option<&'a str> {
    q["attributes"][name].as_str()
}
fn number(q: &Value, name: &str) -> i64 {
    attribute(q, name).and_then(|v| v.parse().ok()).unwrap_or_else(|| NUMBERS.iter().find(|n| n.0 == name).map_or(0, |n| n.1))
}
fn is_fifo(q: &Value) -> bool {
    q["name"].as_str().is_some_and(|n| n.ends_with(".fifo"))
}

/// The attribute checksum that SDKs verify.
fn attributes_md5(attributes: &Map<String, Value>) -> Option<String> {
    if attributes.is_empty() {
        return None;
    }
    let mut names: Vec<_> = attributes.keys().collect();
    names.sort();
    let mut h = Md5::new();
    for n in names {
        let a = &attributes[n];
        let kind = a["DataType"].as_str().unwrap_or("");
        let binary = kind.starts_with("Binary");
        let value = if binary { B64.decode(a["BinaryValue"].as_str().unwrap_or("")).unwrap_or_default() } else { a["StringValue"].as_str().unwrap_or("").into() };
        for part in [n.as_bytes(), kind.as_bytes()] {
            h.update((part.len() as u32).to_be_bytes());
            h.update(part);
        }
        // One byte says whether the value is text or binary.
        h.update([if binary { 2u8 } else { 1 }]);
        h.update((value.len() as u32).to_be_bytes());
        h.update(&value);
    }
    Some(hex::encode(h.finalize()))
}

/// Checks message attributes and returns their size.
fn check_attributes(attributes: &Map<String, Value>) -> Result<usize> {
    if attributes.len() > 10 {
        return Err(AwsError::new(400, "InvalidParameterValue", "Number of message attributes [11 or more] exceeds the allowed maximum [10]."));
    }
    let mut size = 0;
    for (name, a) in attributes {
        let kind = a["DataType"].as_str().unwrap_or("");
        let base = kind.split('.').next().unwrap_or("");
        let value = match base {
            "String" | "Number" => a["StringValue"].as_str().map(str::len),
            "Binary" => a["BinaryValue"].as_str().and_then(|b| B64.decode(b).ok()).map(|b| b.len()),
            _ => return err(400, "InvalidParameterValue", format!("The message attribute '{name}' has an invalid message attribute type, the set of supported type prefixes is Binary, Number, and String.")),
        };
        let Some(len) = value.filter(|n| *n > 0) else {
            return err(400, "InvalidParameterValue", format!("The message attribute '{name}' must contain a non-empty message attribute value for message attribute type '{kind}'."));
        };
        if base == "Number" && a["StringValue"].as_str().is_some_and(|v| v.trim().parse::<f64>().is_err()) {
            return err(400, "InvalidParameterValue", format!("Can't cast the value of message attribute '{name}' to a number."));
        }
        size += name.len() + kind.len() + len;
    }
    Ok(size)
}

impl Sqs {
    pub fn open(data_dir: &Path, kv: Arc<Kv>) -> Result<Arc<Sqs>> {
        let db = Connection::open(data_dir.join("sqs.db"))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
            CREATE TABLE IF NOT EXISTS messages(seq INTEGER PRIMARY KEY AUTOINCREMENT, queue TEXT NOT NULL, id TEXT NOT NULL, body TEXT NOT NULL,
                attributes TEXT NOT NULL, trace TEXT, sent INTEGER NOT NULL, visible_at INTEGER NOT NULL, receives INTEGER NOT NULL DEFAULT 0,
                first_received INTEGER, receipt TEXT, grp TEXT, dedup TEXT, dlq_source TEXT);
            CREATE INDEX IF NOT EXISTS by_queue ON messages(queue, seq);
            CREATE INDEX IF NOT EXISTS by_time ON messages(queue, visible_at);
            CREATE TABLE IF NOT EXISTS dedup(queue TEXT NOT NULL, key TEXT NOT NULL, at INTEGER NOT NULL, id TEXT NOT NULL, seq INTEGER NOT NULL, PRIMARY KEY(queue, key));")?;
        Ok(Arc::new(Sqs { kv, db: Mutex::new(db), settings: Mutex::default(), wake: Default::default() }))
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn settings(&self) -> MutexGuard<'_, ()> {
        self.settings.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub async fn handle(&self, req: Request<Body>, scope: &Scope) -> Response<Body> {
        let host = req.headers().get("host").and_then(|v| v.to_str().ok()).unwrap_or("localhost").to_string();
        let result = match awsjson::read(req, 4 << 20).await {
            Ok((op, input)) => self.call(&op, &input, scope, &host).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(v) => awsjson::reply(&v),
            Err(e) => {
                let mut r = e.json_response();
                // SDKs report this older code, which is what existing error handling looks for.
                let old = match e.code {
                    "QueueDoesNotExist" => "AWS.SimpleQueueService.NonExistentQueue".to_string(),
                    "QueueNameExists" => "QueueAlreadyExists".into(),
                    "BatchEntryIdsNotDistinct" | "BatchRequestTooLong" | "EmptyBatchRequest" | "InvalidBatchEntryId" | "MessageNotInflight" | "TooManyEntriesInBatchRequest" | "UnsupportedOperation" =>
                        format!("AWS.SimpleQueueService.{}", e.code),
                    c => c.into(),
                };
                let side = if e.status < 500 { "Sender" } else { "Receiver" };
                r.headers_mut().insert("x-amzn-query-error", format!("{old};{side}").parse().unwrap());
                r
            }
        }
    }

    pub fn queue(&self, arn: &str) -> Result<Value> {
        self.kv.get(KIND, arn)?.ok_or_else(no_queue)
    }

    /// Finds a queue by URL. Only the path matters, since containers use another host name.
    fn by_url(&self, input: &Value, scope: &Scope) -> Result<Value> {
        let url = need(input, "QueueUrl")?;
        let mut parts = url.trim_end_matches('/').rsplit('/');
        let name = parts.next().unwrap_or("");
        let account = parts.next().filter(|a| a.len() == 12 && a.bytes().all(|b| b.is_ascii_digit())).unwrap_or(scope.account());
        self.queue(&format!("arn:aws:sqs:{}:{account}:{name}", scope.region))
    }

    pub async fn call(&self, op: &str, input: &Value, scope: &Scope, host: &str) -> Result<Value> {
        let url = |q: &Value| format!("http://{host}/{}/{}", q["account"].as_str().unwrap_or(""), q["name"].as_str().unwrap_or(""));
        match op {
            "CreateQueue" => Ok(json!({"QueueUrl": url(&self.create(input, scope)?)})),
            "GetQueueUrl" => {
                let account = input["QueueOwnerAWSAccountId"].as_str().unwrap_or(scope.account());
                Ok(json!({"QueueUrl": url(&self.queue(&format!("arn:aws:sqs:{}:{account}:{}", scope.region, need(input, "QueueName")?))?)}))
            }
            "ListQueues" => {
                let prefix = input["QueueNamePrefix"].as_str().unwrap_or("");
                let all = self.queues(scope)?.iter().filter(|q| q["name"].as_str().unwrap_or("").starts_with(prefix)).map(url).collect();
                page("QueueUrls", all, input)
            }
            "ListDeadLetterSourceQueues" => {
                let q = self.by_url(input, scope)?;
                let mut r = page("queueUrls", self.sources(&q, scope)?.iter().map(url).collect(), input)?;
                if r["queueUrls"].is_null() {
                    r["queueUrls"] = json!([]);
                }
                Ok(r)
            }
            "DeleteQueue" => {
                let _guard = self.settings();
                let q = self.by_url(input, scope)?;
                let arn = q["arn"].as_str().unwrap();
                self.kv.delete(KIND, arn)?;
                self.clear(arn)?;
                self.wake.notify_waiters();
                Ok(json!({}))
            }
            "PurgeQueue" => {
                self.clear(self.by_url(input, scope)?["arn"].as_str().unwrap())?;
                Ok(json!({}))
            }
            "GetQueueAttributes" => {
                let q = self.by_url(input, scope)?;
                let all = self.attributes(&q)?;
                let wanted: Vec<&str> = input["AttributeNames"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                if let Some(n) = wanted.iter().find(|n| **n != "All" && !known(n)) {
                    return err(400, "InvalidAttributeName", format!("Unknown Attribute {n}."));
                }
                let some: Map<_, _> = all.into_iter().filter(|(k, _)| wanted.contains(&"All") || wanted.contains(&k.as_str())).collect();
                Ok(if some.is_empty() { json!({}) } else { json!({"Attributes": some}) })
            }
            "SetQueueAttributes" => {
                let _guard = self.settings();
                let mut q = self.by_url(input, scope)?;
                let new = input["Attributes"].as_object().ok_or_else(|| AwsError::new(400, "MissingParameter", "The request must contain the parameter Attribute.Name."))?;
                self.check_settings(new, is_fifo(&q), scope)?;
                for (k, v) in new {
                    if k == "FifoQueue" {
                        continue;
                    }
                    let all = q["attributes"].as_object_mut().unwrap();
                    // An empty policy removes it.
                    if v == "" { all.remove(k); } else { all.insert(k.clone(), v.clone()); }
                }
                q["modified"] = json!(now_ms());
                self.kv.put(KIND, q["arn"].as_str().unwrap(), &q)?;
                self.wake.notify_waiters();
                Ok(json!({}))
            }
            "ListQueueTags" => {
                let q = self.by_url(input, scope)?;
                Ok(if q["tags"].as_object().is_none_or(Map::is_empty) { json!({}) } else { json!({"Tags": q["tags"]}) })
            }
            "TagQueue" | "UntagQueue" => {
                let _guard = self.settings();
                let mut q = self.by_url(input, scope)?;
                let tags = q["tags"].as_object_mut().unwrap();
                tags.extend(input["Tags"].as_object().cloned().unwrap_or_default());
                for k in input["TagKeys"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    tags.remove(k);
                }
                if tags.len() > 50 {
                    return err(400, "InvalidParameterValue", "A queue can have at most 50 tags.");
                }
                self.kv.put(KIND, q["arn"].as_str().unwrap(), &q)?;
                Ok(json!({}))
            }
            "SendMessage" => {
                let q = self.by_url(input, scope)?;
                self.send(&q, outgoing(input))
            }
            "ReceiveMessage" => self.receive(input, scope).await,
            "DeleteMessage" => {
                let q = self.by_url(input, scope)?;
                self.remove(&q, need(input, "ReceiptHandle")?)?;
                Ok(json!({}))
            }
            "ChangeMessageVisibility" => {
                let q = self.by_url(input, scope)?;
                self.hide(&q, input)?;
                Ok(json!({}))
            }
            "SendMessageBatch" => {
                let q = self.by_url(input, scope)?;
                let total: usize = input["Entries"].as_array().into_iter().flatten().map(|e| {
                    e["MessageBody"].as_str().map_or(0, str::len) + e["MessageAttributes"].as_object().and_then(|a| check_attributes(a).ok()).unwrap_or(0)
                }).sum();
                if total > MAX_BYTES {
                    return err(400, "BatchRequestTooLong", format!("Batch requests cannot be longer than {MAX_BYTES} bytes. You have sent {total} bytes."));
                }
                batch(input, |e| self.send(&q, outgoing(e)))
            }
            "DeleteMessageBatch" => {
                let q = self.by_url(input, scope)?;
                batch(input, |e| self.remove(&q, need(e, "ReceiptHandle")?).map(|_| json!({})))
            }
            "ChangeMessageVisibilityBatch" => {
                let q = self.by_url(input, scope)?;
                batch(input, |e| self.hide(&q, e).map(|_| json!({})))
            }
            "StartMessageMoveTask" => self.redrive(input, scope),
            "ListMessageMoveTasks" => {
                let source = need(input, "SourceArn")?;
                self.queue(source)?;
                let mut all: Vec<_> = self.kv.list(TASK)?.into_iter().filter(|t| t["SourceArn"] == source).collect();
                all.sort_by_key(|t| -t["StartedTimestamp"].as_i64().unwrap_or(0));
                all.truncate(input["MaxResults"].as_u64().unwrap_or(1).clamp(1, 10) as usize);
                Ok(json!({"Results": all}))
            }
            "CancelMessageMoveTask" => err(400, "ResourceNotFoundException", "The task is not running. Tasks finish at once in this emulator."),
            _ => Err(AwsError::not_implemented(format!("sqs:{op}"))),
        }
    }

    fn queues(&self, scope: &Scope) -> Result<Vec<Value>> {
        Ok(self.kv.list(KIND)?.into_iter().filter(|q| q["region"] == scope.region.as_str() && q["account"] == scope.account()).collect())
    }

    /// Queues that use this one as their dead-letter queue.
    fn sources(&self, q: &Value, scope: &Scope) -> Result<Vec<Value>> {
        Ok(self.queues(scope)?.into_iter().filter(|s| redrive_policy(s).is_some_and(|(target, _)| q["arn"] == target.as_str())).collect())
    }

    fn clear(&self, arn: &str) -> Result<()> {
        let db = self.db();
        db.execute("DELETE FROM messages WHERE queue=?", [arn])?;
        db.execute("DELETE FROM dedup WHERE queue=?", [arn])?;
        Ok(())
    }

    fn check_settings(&self, new: &Map<String, Value>, fifo: bool, scope: &Scope) -> Result<()> {
        for (k, v) in new {
            let v = v.as_str().ok_or_else(|| AwsError::new(400, "InvalidAttributeValue", format!("Invalid value for the parameter {k}.")))?;
            let invalid = || AwsError::new(400, "InvalidAttributeValue", format!("Invalid value for the parameter {k}."));
            if let Some((_, _, low, high)) = NUMBERS.iter().find(|n| n.0 == k) {
                v.parse::<i64>().ok().filter(|n| (low..=high).contains(&n)).ok_or_else(invalid)?;
            } else if FIFO_ONLY.contains(&k.as_str()) {
                if !fifo {
                    return err(400, "InvalidAttributeName", format!("Unknown Attribute {k}."));
                }
                let allowed: &[&str] = match k.as_str() {
                    "FifoQueue" => &["true"],
                    "ContentBasedDeduplication" => &["true", "false"],
                    "DeduplicationScope" => &["queue", "messageGroup"],
                    _ => &["perQueue", "perMessageGroupId"],
                };
                if !allowed.contains(&v) {
                    return Err(invalid());
                }
            } else if !OTHER.contains(&k.as_str()) {
                return err(400, "InvalidAttributeName", format!("Unknown Attribute {k}."));
            } else if k == "RedrivePolicy" && !v.is_empty() {
                let reason = |why: &str| bad_value("RedrivePolicy", v, why);
                let p: Value = serde_json::from_str(v).map_err(|_| reason("Redrive policy is not a valid JSON map."))?;
                let (target, _) = parse_redrive(&p).ok_or_else(|| reason("Redrive policy must contain deadLetterTargetArn and a maxReceiveCount between 1 and 1000."))?;
                if target.ends_with(".fifo") != fifo {
                    return Err(reason("Dead-letter queue must be same type of queue as the source."));
                }
                if !target.starts_with(&format!("arn:aws:sqs:{}:{}:", scope.region, scope.account())) || self.kv.get(KIND, &target)?.is_none() {
                    return Err(reason("Dead letter target does not exist."));
                }
            }
        }
        Ok(())
    }

    pub fn create(&self, input: &Value, scope: &Scope) -> Result<Value> {
        let _guard = self.settings();
        let name = need(input, "QueueName")?;
        let empty = Map::new();
        let given = input["Attributes"].as_object().unwrap_or(&empty);
        let fifo = name.ends_with(".fifo");
        let base = name.strip_suffix(".fifo").unwrap_or(name);
        if name.len() > 80 || base.is_empty() || !base.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            return err(400, "InvalidParameterValue", "Can only include alphanumeric characters, hyphens, or underscores. 1 to 80 in length");
        }
        if fifo != given.contains_key("FifoQueue") {
            return err(400, "InvalidParameterValue", if fifo { "The queue name ends in .fifo, so the FifoQueue attribute must be true" } else { "The name of a FIFO queue can only include alphanumeric characters, hyphens, or underscores, must end with .fifo suffix and be 1 to 80 in length." });
        }
        self.check_settings(given, fifo, scope)?;
        let arn = format!("arn:aws:sqs:{}:{}:{name}", scope.region, scope.account());
        if let Some(old) = self.kv.get(KIND, &arn)? {
            let current = self.attributes(&old)?;
            if let Some((k, _)) = given.iter().find(|(k, v)| current.get(*k) != Some(*v)) {
                return err(400, "QueueNameExists", format!("A queue already exists with the same name and a different value for attribute {k}"));
            }
            return Ok(old);
        }
        self.clear(&arn)?;
        let now = now_ms();
        let kept: Map<_, _> = given.iter().filter(|(_, v)| *v != "").map(|(k, v)| (k.clone(), v.clone())).collect();
        let tags = input["tags"].as_object().or(input["Tags"].as_object()).cloned().unwrap_or_default();
        let q = json!({"name": name, "account": scope.account(), "region": scope.region, "arn": arn, "created": now, "modified": now, "attributes": kept, "tags": tags});
        self.kv.put(KIND, &arn, &q)?;
        Ok(q)
    }

    fn attributes(&self, q: &Value) -> Result<Map<String, Value>> {
        let mut a = q["attributes"].as_object().cloned().unwrap_or_default();
        let mut set = |k: &str, v: String| { a.entry(k).or_insert(json!(v)); };
        for n in NUMBERS {
            set(n.0, n.1.to_string());
        }
        set("SqsManagedSseEnabled", "true".into());
        if is_fifo(q) {
            for (k, v) in [("ContentBasedDeduplication", "false"), ("DeduplicationScope", "queue"), ("FifoThroughputLimit", "perQueue")] {
                set(k, v.into());
            }
        }
        set("QueueArn", q["arn"].as_str().unwrap_or("").into());
        set("CreatedTimestamp", (q["created"].as_i64().unwrap_or(0) / 1000).to_string());
        set("LastModifiedTimestamp", (q["modified"].as_i64().unwrap_or(0) / 1000).to_string());
        let (ready, hidden, delayed): (i64, i64, i64) = self.db().query_row(
            "SELECT COALESCE(SUM(visible_at<=?1),0), COALESCE(SUM(visible_at>?1 AND receipt IS NOT NULL),0), COALESCE(SUM(visible_at>?1 AND receipt IS NULL),0) FROM messages WHERE queue=?2 AND sent>?3",
            params![now_ms(), q["arn"].as_str(), now_ms() - number(q, "MessageRetentionPeriod") * 1000], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        set("ApproximateNumberOfMessages", ready.to_string());
        set("ApproximateNumberOfMessagesNotVisible", hidden.to_string());
        set("ApproximateNumberOfMessagesDelayed", delayed.to_string());
        Ok(a)
    }

    pub fn send(&self, q: &Value, m: Outgoing) -> Result<Value> {
        if m.body.is_empty() {
            return err(400, "MissingParameter", "The request must contain the parameter MessageBody.");
        }
        if m.body.chars().any(|c| (c < ' ' && !matches!(c, '\t' | '\n' | '\r')) || matches!(c, '\u{FFFE}' | '\u{FFFF}')) {
            return err(400, "InvalidMessageContents", "Invalid characters found. Valid unicode characters are #x9 | #xA | #xD | #x20 to #xD7FF | #xE000 to #xFFFD | #x10000 to #x10FFFF");
        }
        let empty = Map::new();
        let attributes = m.attributes.and_then(Value::as_object).unwrap_or(&empty);
        let limit = number(q, "MaximumMessageSize");
        if (m.body.len() + check_attributes(attributes)?) as i64 > limit {
            return err(400, "InvalidParameterValue", format!("One or more parameters are invalid. Reason: Message must be shorter than {limit} bytes."));
        }
        if let Some(d) = m.delay && !(0..=900).contains(&d) {
            return Err(bad_value("DelaySeconds", d, "DelaySeconds must be >= 0 and <= 900."));
        }
        let fifo = is_fifo(q);
        let content_hash;
        let mut dedup = m.dedup;
        if fifo {
            if m.group.is_none() {
                return err(400, "MissingParameter", "The request must contain the parameter MessageGroupId.");
            }
            if m.delay.unwrap_or(0) > 0 {
                return Err(bad_value("DelaySeconds", m.delay.unwrap(), "The request include parameter that is not valid for this queue type."));
            }
            if dedup.is_none() {
                if attribute(q, "ContentBasedDeduplication") != Some("true") {
                    return err(400, "InvalidParameterValue", "The queue should either have ContentBasedDeduplication enabled or MessageDeduplicationId provided explicitly");
                }
                content_hash = hex::encode(sha2::Sha256::digest(m.body.as_bytes()));
                dedup = Some(&content_hash);
            }
        } else if dedup.is_some() {
            return Err(bad_value("MessageDeduplicationId", dedup.unwrap(), "The request include parameter that is not valid for this queue type."));
        }
        for (name, v) in [("MessageGroupId", m.group), ("MessageDeduplicationId", dedup)] {
            if let Some(v) = v && (v.is_empty() || v.len() > 128 || !v.bytes().all(|b| b.is_ascii_graphic())) {
                return Err(bad_value(name, v, "It can only include alphanumeric and punctuation characters. 1 to 128 in length."));
            }
        }
        let arn = q["arn"].as_str().unwrap();
        let now = now_ms();
        let trace = m.system.and_then(|s| s["AWSTraceHeader"]["StringValue"].as_str());
        let mut db = self.db();
        let tx = db.transaction()?;
        let key = dedup.filter(|_| fifo).map(|d| if attribute(q, "DeduplicationScope") == Some("messageGroup") { format!("{} {d}", m.group.unwrap()) } else { d.to_string() });
        let mut known: Option<(String, i64)> = None;
        if let Some(key) = &key {
            tx.execute("DELETE FROM dedup WHERE queue=? AND at<=?", params![arn, now - DEDUP_MS])?;
            known = tx.query_row("SELECT id,seq FROM dedup WHERE queue=? AND key=?", [arn, key], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        }
        let (id, seq) = match known {
            // A repeat is accepted but not delivered again.
            Some(k) => k,
            None => {
                let id = uuid::Uuid::new_v4().to_string();
                let delay = m.delay.filter(|_| !fifo).unwrap_or(number(q, "DelaySeconds"));
                tx.execute("INSERT INTO messages(queue,id,body,attributes,trace,sent,visible_at,grp,dedup) VALUES(?,?,?,?,?,?,?,?,?)",
                    params![arn, id, m.body, Value::Object(attributes.clone()).to_string(), trace, now, now + delay * 1000, m.group, dedup])?;
                let seq = tx.last_insert_rowid();
                if let Some(key) = &key {
                    tx.execute("INSERT INTO dedup VALUES(?,?,?,?,?)", params![arn, key, now, id, seq])?;
                }
                (id, seq)
            }
        };
        tx.commit()?;
        drop(db);
        self.wake.notify_waiters();
        let mut out = json!({"MessageId": id, "MD5OfMessageBody": md5_hex(m.body.as_bytes())});
        if let Some(h) = attributes_md5(attributes) {
            out["MD5OfMessageAttributes"] = json!(h);
        }
        if let Some(h) = m.system.and_then(Value::as_object).and_then(attributes_md5) {
            out["MD5OfMessageSystemAttributes"] = json!(h);
        }
        if fifo {
            out["SequenceNumber"] = json!(sequence(seq));
        }
        Ok(out)
    }

    async fn receive(&self, input: &Value, scope: &Scope) -> Result<Value> {
        let range = |name: &str, low: i64, high: i64| match input[name].as_i64() {
            Some(n) if !(low..=high).contains(&n) => Err(bad_value(name, n, &format!("Must be between {low} and {high}, if provided."))),
            n => Ok(n),
        };
        let max = range("MaxNumberOfMessages", 1, 10)?.unwrap_or(1) as usize;
        let visibility = range("VisibilityTimeout", 0, 43_200)?;
        let wait = range("WaitTimeSeconds", 0, 20)?;
        let mut deadline = None;
        loop {
            // Registered before looking, so a message sent in between is not missed.
            let woken = self.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            let q = self.by_url(input, scope)?;
            let until = *deadline.get_or_insert_with(|| now_ms() + wait.unwrap_or(number(&q, "ReceiveMessageWaitTimeSeconds")) * 1000);
            let (found, next) = self.take(&q, max, visibility)?;
            let now = now_ms();
            if !found.is_empty() {
                return Ok(json!({"Messages": found.iter().map(|m| describe(m, input, scope, is_fifo(&q))).collect::<Vec<_>>()}));
            }
            if now >= until {
                return Ok(json!({}));
            }
            let pause = (until - now).min(next.map_or(i64::MAX, |n| (n - now).max(1)));
            let _ = tokio::time::timeout(Duration::from_millis(pause as u64), woken).await;
        }
    }

    /// Takes available messages, and says when the next hidden one will reappear.
    fn take(&self, q: &Value, max: usize, visibility: Option<i64>) -> Result<(Vec<Message>, Option<i64>)> {
        let arn = q["arn"].as_str().unwrap();
        let fifo = is_fifo(q);
        let redrive = redrive_policy(q).filter(|(target, _)| self.queue(target).is_ok());
        let now = now_ms();
        let hidden_until = now + visibility.unwrap_or(number(q, "VisibilityTimeout")) * 1000;
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM messages WHERE queue=? AND sent<=?", params![arn, now - number(q, "MessageRetentionPeriod") * 1000])?;
        let candidates: Vec<(i64, Option<String>, i64)> = {
            // FIFO has to see hidden messages too, because they hold back their group.
            let mut s = tx.prepare(if fifo { "SELECT seq,grp,visible_at FROM messages WHERE queue=?1 AND ?2=?2 ORDER BY seq LIMIT 20000" } else {
                "SELECT seq,grp,visible_at FROM messages WHERE queue=?1 AND visible_at<=?2 ORDER BY seq LIMIT 200" })?;
            s.query_map(params![arn, now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?
        };
        let (mut out, mut held, mut moved) = (vec![], HashSet::new(), false);
        for (seq, group, visible_at) in candidates {
            if out.len() == max {
                break;
            }
            if fifo && (visible_at > now || held.contains(&group)) {
                held.insert(group);
                continue;
            }
            let mut m = tx.query_row(&format!("SELECT {COLUMNS} FROM messages WHERE seq=?"), [seq], row)?;
            if let Some((target, _)) = redrive.as_ref().filter(|(_, limit)| m.receives >= *limit) {
                // FIFO dead-letter queues restart the retention clock; standard ones do not.
                tx.execute("UPDATE messages SET queue=?, dlq_source=?, visible_at=?, receives=0, first_received=NULL, receipt=NULL, sent=? WHERE seq=?",
                    params![target, arn, now, if fifo { now } else { m.sent }, seq])?;
                moved = true;
                continue;
            }
            m.receives += 1;
            m.first_received.get_or_insert(now);
            m.receipt = Some(B64.encode(format!("{seq}:{}", uuid::Uuid::new_v4())));
            tx.execute("UPDATE messages SET receives=?, first_received=?, receipt=?, visible_at=? WHERE seq=?",
                params![m.receives, m.first_received, m.receipt, hidden_until, seq])?;
            out.push(m);
        }
        let next = tx.query_row("SELECT MIN(visible_at) FROM messages WHERE queue=? AND visible_at>?", params![arn, now], |r| r.get(0))?;
        tx.commit()?;
        drop(db);
        if moved {
            self.wake.notify_waiters();
        }
        Ok((out, next))
    }

    /// Finds the message a receipt handle refers to, if it is still the latest handle.
    fn held(&self, q: &Value, receipt: &str) -> Result<Option<(i64, i64)>> {
        let seq: i64 = B64.decode(receipt).ok().and_then(|b| String::from_utf8(b).ok()).and_then(|s| s.split_once(':')?.0.parse().ok())
            .ok_or_else(|| AwsError::new(400, "ReceiptHandleIsInvalid", format!("The input receipt handle \"{receipt}\" is not a valid receipt handle.")))?;
        Ok(self.db().query_row("SELECT seq,visible_at FROM messages WHERE seq=? AND queue=? AND receipt=?", params![seq, q["arn"].as_str(), receipt], |r| Ok((r.get(0)?, r.get(1)?))).optional()?)
    }

    fn remove(&self, q: &Value, receipt: &str) -> Result<()> {
        let Some((seq, visible_at)) = self.held(q, receipt)? else { return Ok(()) };
        if is_fifo(q) && visible_at <= now_ms() {
            return Err(bad_value("ReceiptHandle", receipt, "The receipt handle has expired."));
        }
        self.db().execute("DELETE FROM messages WHERE seq=? AND receipt=?", params![seq, receipt])?;
        // The next message of a FIFO group may now be available.
        self.wake.notify_waiters();
        Ok(())
    }

    fn hide(&self, q: &Value, input: &Value) -> Result<()> {
        let receipt = need(input, "ReceiptHandle")?;
        let seconds = input["VisibilityTimeout"].as_i64().ok_or_else(|| AwsError::new(400, "MissingParameter", "The request must contain the parameter VisibilityTimeout."))?;
        if !(0..=43_200).contains(&seconds) {
            return Err(bad_value("VisibilityTimeout", seconds, "VisibilityTimeout must be an integer between 0 and 43200."));
        }
        let now = now_ms();
        match self.held(q, receipt)? {
            None => Err(bad_value("ReceiptHandle", receipt, "Message does not exist or is not available for visibility timeout change.")),
            Some((_, visible_at)) if visible_at <= now => err(400, "MessageNotInflight", "The message referred to isn't in flight."),
            Some((seq, _)) => {
                self.db().execute("UPDATE messages SET visible_at=? WHERE seq=? AND receipt=?", params![now + seconds * 1000, seq, receipt])?;
                self.wake.notify_waiters();
                Ok(())
            }
        }
    }

    fn redrive(&self, input: &Value, scope: &Scope) -> Result<Value> {
        let source = need(input, "SourceArn")?;
        let q = self.queue(source).map_err(|_| AwsError::new(400, "ResourceNotFoundException", "The resource that you specified for the SourceArn parameter doesn't exist."))?;
        if self.sources(&q, scope)?.is_empty() {
            return Err(bad_value("SourceArn", source, "Source queue must be configured as a Dead Letter Queue."));
        }
        let target = input["DestinationArn"].as_str();
        if let Some(t) = target {
            self.queue(t).map_err(|_| AwsError::new(400, "ResourceNotFoundException", "The resource that you specified for the DestinationArn parameter doesn't exist."))?;
        }
        let existing: Vec<String> = self.queues(scope)?.iter().filter_map(|q| q["arn"].as_str().map(String::from)).collect();
        let now = now_ms();
        let moved = {
            let mut db = self.db();
            let tx = db.transaction()?;
            let mut moved = 0;
            // Without a destination, each message returns to the queue it came from.
            for to in target.map(|t| vec![t.to_string()]).unwrap_or(existing) {
                moved += tx.execute("UPDATE messages SET queue=?1, visible_at=?2, sent=?2, receives=0, first_received=NULL, receipt=NULL, dlq_source=NULL WHERE queue=?3 AND visible_at<=?2 AND (?4 OR dlq_source=?1)",
                    params![to, now, source, target.is_some()])?;
            }
            tx.commit()?;
            moved
        };
        self.wake.notify_waiters();
        let handle = B64.encode(json!({"taskId": uuid::Uuid::new_v4().to_string(), "sourceArn": source}).to_string());
        let mut task = json!({"Status": "COMPLETED", "SourceArn": source, "ApproximateNumberOfMessagesMoved": moved, "ApproximateNumberOfMessagesToMove": moved, "StartedTimestamp": now});
        if let Some(t) = target {
            task["DestinationArn"] = json!(t);
        }
        self.kv.put(TASK, &handle, &task)?;
        Ok(json!({"TaskHandle": handle}))
    }

    /// The first messages in a queue, without receiving them. For the web interface.
    pub fn peek(&self, arn: &str) -> Result<Value> {
        let q = self.queue(arn)?;
        let now = now_ms();
        let db = self.db();
        let mut s = db.prepare(&format!("SELECT {COLUMNS} FROM messages WHERE queue=? AND sent>? ORDER BY seq LIMIT 100"))?;
        let all = s.query_map(params![arn, now - number(&q, "MessageRetentionPeriod") * 1000], row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(json!(all.iter().map(|m| json!({
            "id": m.id, "body": m.body, "attributes": m.attributes, "sent": iso(m.sent), "receives": m.receives, "group": m.group,
            "state": if m.visible_at <= now { "ready" } else if m.receipt.is_some() { "in flight" } else { "delayed" }
        })).collect::<Vec<_>>()))
    }
}

fn known(name: &str) -> bool {
    NUMBERS.iter().any(|n| n.0 == name) || FIFO_ONLY.contains(&name) || OTHER.contains(&name) || matches!(name,
        "QueueArn" | "CreatedTimestamp" | "LastModifiedTimestamp" | "ApproximateNumberOfMessages" | "ApproximateNumberOfMessagesNotVisible" | "ApproximateNumberOfMessagesDelayed")
}

fn parse_redrive(p: &Value) -> Option<(String, i64)> {
    let n = &p["maxReceiveCount"];
    let n = n.as_i64().or_else(|| n.as_str()?.parse().ok())?;
    Some((p["deadLetterTargetArn"].as_str()?.to_string(), n)).filter(|(_, n)| (1..=1000).contains(n))
}
fn redrive_policy(q: &Value) -> Option<(String, i64)> {
    parse_redrive(&serde_json::from_str(attribute(q, "RedrivePolicy")?).ok()?)
}

fn outgoing(v: &Value) -> Outgoing<'_> {
    Outgoing {
        body: v["MessageBody"].as_str().unwrap_or(""), delay: v["DelaySeconds"].as_i64(),
        attributes: v.get("MessageAttributes"), system: v.get("MessageSystemAttributes"),
        group: v["MessageGroupId"].as_str(), dedup: v["MessageDeduplicationId"].as_str(),
    }
}

fn page(name: &str, all: Vec<String>, input: &Value) -> Result<Value> {
    let start = match input["NextToken"].as_str() {
        None => 0,
        Some(t) => t.parse::<usize>().map_err(|_| bad_value("NextToken", t, "It is not a token this service returned."))?,
    };
    let max = input["MaxResults"].as_u64().unwrap_or(1000).clamp(1, 1000) as usize;
    let some: Vec<_> = all.iter().skip(start).take(max).collect();
    let mut out = if some.is_empty() { json!({}) } else { json!({name: some}) };
    // As on AWS, paging only happens when MaxResults is given.
    if !input["MaxResults"].is_null() && start + max < all.len() {
        out["NextToken"] = json!((start + max).to_string());
    }
    Ok(out)
}

fn batch(input: &Value, each: impl Fn(&Value) -> Result<Value>) -> Result<Value> {
    let entries = input["Entries"].as_array().filter(|e| !e.is_empty()).ok_or_else(|| AwsError::new(400, "EmptyBatchRequest", "There should be at least one entry in the request."))?;
    if entries.len() > 10 {
        return err(400, "TooManyEntriesInBatchRequest", format!("Maximum number of entries per request are 10. You have sent {}.", entries.len()));
    }
    let mut ids = HashSet::new();
    for e in entries {
        let id = e["Id"].as_str().unwrap_or("");
        if id.is_empty() || id.len() > 80 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            return err(400, "InvalidBatchEntryId", "A batch entry id can only contain alphanumeric characters, hyphens and underscores. It can be at most 80 letters long.");
        }
        if !ids.insert(id) {
            return err(400, "BatchEntryIdsNotDistinct", format!("Id {id} repeated."));
        }
    }
    let (mut good, mut bad) = (vec![], vec![]);
    for e in entries {
        match each(e) {
            Ok(mut v) => {
                v["Id"] = e["Id"].clone();
                good.push(v);
            }
            Err(x) => bad.push(json!({"Id": e["Id"], "SenderFault": x.status < 500, "Code": x.code, "Message": x.message})),
        }
    }
    Ok(if bad.is_empty() { json!({"Successful": good}) } else { json!({"Successful": good, "Failed": bad}) })
}

fn describe(m: &Message, input: &Value, scope: &Scope, fifo: bool) -> Value {
    let names = |key: &str| input[key].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>();
    let system = [names("AttributeNames"), names("MessageSystemAttributeNames")].concat();
    let mut a = Map::new();
    let mut add = |k: &str, v: Option<String>| {
        if let Some(v) = v && (system.contains(&"All") || system.contains(&k)) {
            a.insert(k.into(), json!(v));
        }
    };
    add("SenderId", Some(scope.account().into()));
    add("SentTimestamp", Some(m.sent.to_string()));
    add("ApproximateReceiveCount", Some(m.receives.to_string()));
    add("ApproximateFirstReceiveTimestamp", m.first_received.map(|t| t.to_string()));
    add("SequenceNumber", fifo.then(|| sequence(m.seq)));
    add("MessageDeduplicationId", m.dedup.clone());
    add("MessageGroupId", m.group.clone());
    add("AWSTraceHeader", m.trace.clone());
    add("DeadLetterQueueSourceArn", m.dlq_source.clone());
    let mut out = json!({"MessageId": m.id, "ReceiptHandle": m.receipt, "Body": m.body, "MD5OfBody": md5_hex(m.body.as_bytes())});
    if !a.is_empty() {
        out["Attributes"] = json!(a);
    }
    let wanted = names("MessageAttributeNames");
    let chosen: Map<_, _> = m.attributes.as_object().into_iter().flatten().filter(|(k, _)| wanted.iter().any(|w| {
        *w == "All" || w == k || w.strip_suffix(".*").is_some_and(|p| p.is_empty() || k.starts_with(p))
    })).map(|(k, v)| (k.clone(), v.clone())).collect();
    if let Some(h) = attributes_md5(&chosen) {
        out["MessageAttributes"] = json!(chosen);
        out["MD5OfMessageAttributes"] = json!(h);
    }
    out
}
