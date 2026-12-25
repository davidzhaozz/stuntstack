//! Event source mappings: they read from queues and streams, and call functions with what they find.
use super::*;
use std::collections::HashMap;

const POSITION: &str = "lambda-position";
/// Settings that belong to kinds of sources we do not have.
const UNSUPPORTED: &[&str] = &["TumblingWindowInSeconds", "Topics", "Queues", "SourceAccessConfigurations", "SelfManagedEventSource", "DocumentDBEventSourceConfig", "KMSKeyArn"];

fn kind(arn: &str) -> &str {
    arn.split(':').nth(2).unwrap_or("")
}

/// How a round ended, and which records have to come back.
enum Round {
    Good,
    /// Identifiers of the records that failed; empty means all of them.
    Bad(Vec<String>, String),
    Busy,
}

impl Lambda {
    pub(super) fn mapping<'a>(self: &Arc<Self>, method: &Method, id: Option<&str>, q: &dyn Fn(&str) -> Option<&'a str>, input: &Value, scope: &Scope) -> Result<Response<Body>> {
        let show = |m: &Value| {
            let mut m = m.clone();
            m.as_object_mut().unwrap().retain(|k, _| !k.starts_with(char::is_lowercase));
            m
        };
        let find = |id: &str| self.kv.get(SOURCE, id)?.ok_or_else(|| missing("The resource you requested does not exist."));
        match (method, id) {
            (&Method::GET, None) => {
                let mut all = vec![];
                let wanted = q("FunctionName").map(|n| self.find(n, scope).map(|f| f.0["arn"].as_str().unwrap_or("").to_string())).transpose()?;
                for m in self.kv.list(SOURCE)? {
                    let arn = m["FunctionArn"].as_str().unwrap_or("");
                    if arn.starts_with(&Self::arn(scope, "")) && wanted.as_deref().is_none_or(|w| arn == w || arn.strip_prefix(w).is_some_and(|r| r.starts_with(':'))) && q("EventSourceArn").is_none_or(|a| m["EventSourceArn"] == a) {
                        all.push(show(&m));
                    }
                }
                page("EventSourceMappings", all, q)
            }
            (&Method::GET, Some(id)) => reply(200, show(&find(id)?)),
            (&Method::DELETE, Some(id)) => {
                let mut m = show(&find(id)?);
                self.kv.delete(SOURCE, id)?;
                self.kv.delete(POSITION, id)?;
                m["State"] = json!("Deleting");
                reply(202, m)
            }
            (&Method::POST, None) | (&Method::PUT, Some(_)) => {
                let old = id.map(find).transpose()?;
                let fresh = old.is_none();
                for k in UNSUPPORTED {
                    if !input[*k].is_null() && input[*k] != 0 && input[*k].as_array().is_none_or(|a| !a.is_empty()) {
                        return Err(AwsError::not_implemented(format!("The event source setting {k}")));
                    }
                }
                let uuid = id.map_or_else(|| uuid::Uuid::new_v4().to_string(), String::from);
                let mut m = old.unwrap_or_else(|| json!({"UUID": uuid, "tags": input["Tags"].as_object().cloned().unwrap_or_default(), "on": true}));
                let source = if fresh { need(input, "EventSourceArn")?.to_string() } else { m["EventSourceArn"].as_str().unwrap_or("").to_string() };
                let queue = match kind(&source) {
                    "sqs" => true,
                    "dynamodb" => false,
                    _ => return Err(AwsError::not_implemented(format!("The Lambda event source {source}"))),
                };
                if fresh || !input["FunctionName"].is_null() {
                    let (f, qualifier) = self.find(need(input, "FunctionName")?, scope)?;
                    Self::version(&f, qualifier.as_deref())?;
                    m["FunctionArn"] = json!(format!("{}{}", f["arn"].as_str().unwrap_or(""), qualifier.map_or(String::new(), |q| format!(":{q}"))));
                }
                if fresh {
                    if self.kv.list(SOURCE)?.iter().any(|o| o["EventSourceArn"] == source.as_str() && o["FunctionArn"] == m["FunctionArn"]) {
                        return Err(conflict(format!("An event source mapping with {} arn (\" {source} \") and function (\" {} \") already exists. Please update or delete the existing mapping.", if queue { "SQS" } else { "DynamoDB" }, input["FunctionName"].as_str().unwrap_or(""))));
                    }
                    m["EventSourceArn"] = json!(source);
                    m["EventSourceMappingArn"] = json!(format!("arn:aws:lambda:{}:{}:event-source-mapping:{uuid}", scope.region, scope.account()));
                    m["LastProcessingResult"] = json!("No records processed");
                    m["FunctionResponseTypes"] = json!([]);
                    m["MaximumBatchingWindowInSeconds"] = json!(0);
                    m["BatchSize"] = json!(if queue { 10 } else { 100 });
                    m["StateTransitionReason"] = json!("USER_INITIATED");
                    if queue {
                        self.targets.sqs.queue(&source).map_err(|_| bad(format!("Error occurred while ReceiveMessage. SQS Error Code: AWS.SimpleQueueService.NonExistentQueue. SQS Error Message: The specified queue does not exist: {source}")))?;
                    } else {
                        let from = need(input, "StartingPosition")?;
                        if !matches!(from, "TRIM_HORIZON" | "LATEST") {
                            return Err(bad("DynamoDB streams can start at TRIM_HORIZON or LATEST"));
                        }
                        self.kv.put(POSITION, &uuid, &json!(self.iterator(&source, from, None)?))?;
                        m["StartingPosition"] = json!(from);
                        for (k, v) in [("MaximumRetryAttempts", -1), ("MaximumRecordAgeInSeconds", -1), ("ParallelizationFactor", 1)] {
                            m[k] = json!(v);
                        }
                        m["BisectBatchOnFunctionError"] = json!(false);
                        m["DestinationConfig"] = json!({"OnFailure": {}});
                    }
                }
                for k in ["BatchSize", "MaximumBatchingWindowInSeconds", "FunctionResponseTypes", "MaximumRetryAttempts", "MaximumRecordAgeInSeconds", "ParallelizationFactor", "BisectBatchOnFunctionError", "DestinationConfig", "ScalingConfig", "FilterCriteria"] {
                    if !input[k].is_null() {
                        m[k] = input[k].clone();
                    }
                }
                let (size, window) = (m["BatchSize"].as_i64().unwrap_or(0), m["MaximumBatchingWindowInSeconds"].as_i64().unwrap_or(0));
                let fifo = source.ends_with(".fifo");
                if !(1..=if fifo { 10 } else { 10_000 }).contains(&size) || !(0..=300).contains(&window) || (fifo && window > 0) {
                    return Err(bad("BatchSize or MaximumBatchingWindowInSeconds is outside the range allowed for this source"));
                }
                if queue && size > 10 && window == 0 {
                    return Err(bad("Maximum batch window in seconds must be greater than 0 if maximum batch size is greater than 10"));
                }
                if m["ScalingConfig"]["MaximumConcurrency"].as_i64().is_some_and(|n| !(2..=1000).contains(&n)) {
                    return Err(bad("MaximumConcurrency must be between 2 and 1000"));
                }
                if let Some(a) = m["DestinationConfig"]["OnFailure"]["Destination"].as_str().filter(|a| !Targets::supported(a)) {
                    return Err(AwsError::not_implemented(format!("The Lambda destination {a}")));
                }
                for f in m["FilterCriteria"]["Filters"].as_array().into_iter().flatten() {
                    let p: Value = f["Pattern"].as_str().and_then(|p| serde_json::from_str(p).ok()).ok_or_else(|| bad("Invalid filter pattern definition."))?;
                    pattern::validate(&p).map_err(|e| bad(format!("Invalid filter pattern definition. {e}")))?;
                }
                m["on"] = json!(input["Enabled"].as_bool().unwrap_or(m["on"] == true));
                m["State"] = json!(if m["on"] == true { "Enabled" } else { "Disabled" });
                m["LastModified"] = json!(now_ms() as f64 / 1000.0);
                m["rev"] = json!(uuid::Uuid::new_v4().to_string());
                self.kv.put(SOURCE, &uuid, &m)?;
                let mut shown = show(&m);
                shown["State"] = json!(if fresh { "Creating" } else { "Updating" });
                reply(202, shown)
            }
            _ => Err(AwsError::not_implemented("This event source request")),
        }
    }

    fn iterator(&self, stream: &str, kind: &str, after: Option<&str>) -> Result<String> {
        let scope = Scope::new("", "us-east-1", "dynamodb");
        let found = self.dynamo.streams("DescribeStream", &json!({"StreamArn": stream}), &scope).map_err(|e| bad(format!("Stream not found: {stream} ({})", e.message)))?;
        let shard = &found["StreamDescription"]["Shards"][0]["ShardId"];
        let i = self.dynamo.streams("GetShardIterator", &json!({"StreamArn": stream, "ShardId": shard, "ShardIteratorType": kind, "SequenceNumber": after}), &scope)?;
        Ok(i["ShardIterator"].as_str().unwrap_or("").into())
    }

    /// Keeps one reader going for each mapping, and restarts it when its settings change.
    pub(super) async fn poll_sources(self: Arc<Self>) {
        let mut going: HashMap<String, (Value, tokio::sync::watch::Sender<bool>)> = HashMap::new();
        loop {
            let all = self.kv.list(SOURCE).unwrap_or_default();
            going.retain(|id, (rev, stop)| {
                let keep = all.iter().any(|m| m["UUID"] == id.as_str() && m["rev"] == *rev && m["on"] == true);
                if !keep {
                    // Readers finish what they already took, so nothing is lost.
                    let _ = stop.send(true);
                }
                keep
            });
            for m in all.into_iter().filter(|m| m["on"] == true) {
                let id = m["UUID"].as_str().unwrap_or("").to_string();
                if !going.contains_key(&id) {
                    let (stop, stopped) = tokio::sync::watch::channel(false);
                    going.insert(id, (m["rev"].clone(), stop));
                    if kind(m["EventSourceArn"].as_str().unwrap_or("")) == "sqs" {
                        tokio::spawn(self.clone().read_queue(m, stopped));
                    } else {
                        tokio::spawn(self.clone().read_stream(m, stopped));
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Calls the function with a batch and works out what failed.
    async fn round(self: &Arc<Self>, m: &Value, records: &[Value]) -> Round {
        let all = |why: String| Round::Bad(vec![], why);
        let payload = json!({"Records": records}).to_string();
        let done = match self.invoke(m["FunctionArn"].as_str().unwrap_or(""), payload.into(), Options::default()).await {
            Ok(d) => d,
            Err(e) if e.code == "TooManyRequestsException" => return Round::Busy,
            Err(e) => return all(e.message),
        };
        let failed = done.error.is_some();
        let body = done.bytes().await;
        if failed {
            return all(String::from_utf8_lossy(&body).into());
        }
        if !m["FunctionResponseTypes"].as_array().is_some_and(|t| t.iter().any(|t| t == "ReportBatchItemFailures")) {
            return Round::Good;
        }
        let v: Value = serde_json::from_slice(&body).unwrap_or_default();
        match v["batchItemFailures"].as_array() {
            None => if v.is_null() || v.as_object().is_some_and(|o| o.is_empty() || v["batchItemFailures"].is_null()) { Round::Good } else { all("The function's answer is not a batch response".into()) },
            Some(f) if f.is_empty() => Round::Good,
            Some(f) => {
                let ids: Vec<String> = f.iter().filter_map(|x| x["itemIdentifier"].as_str()).filter(|x| !x.is_empty()).map(String::from).collect();
                let known = |id: &String| records.iter().any(|r| r["messageId"] == id.as_str() || r["dynamodb"]["SequenceNumber"] == id.as_str());
                // One wrong identifier makes the whole batch count as failed.
                if ids.len() < f.len() || !ids.iter().all(known) { all("The function reported an unknown record".into()) } else { Round::Bad(ids, "The function reported failed records".into()) }
            }
        }
    }

    fn result(&self, m: &Value, text: &str) {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let id = m["UUID"].as_str().unwrap_or("");
        if let Ok(Some(mut now)) = self.kv.get(SOURCE, id) && now["LastProcessingResult"] != text {
            now["LastProcessingResult"] = json!(text);
            let _ = self.kv.put(SOURCE, id, &now);
        }
    }

    async fn read_queue(self: Arc<Self>, m: Value, stop: tokio::sync::watch::Receiver<bool>) {
        let arn = m["EventSourceArn"].as_str().unwrap_or("").to_string();
        let mut part = arn.split(':').skip(3);
        let (region, account, name) = (part.next().unwrap_or(""), part.next().unwrap_or(""), part.next().unwrap_or(""));
        let scope = Arc::new(Scope::new(account, region, "sqs"));
        let url = format!("http://local/{account}/{name}");
        let size = m["BatchSize"].as_u64().unwrap_or(10) as usize;
        let window = Duration::from_secs(m["MaximumBatchingWindowInSeconds"].as_u64().unwrap_or(0));
        // Lambda starts with five readers.
        let slots = Arc::new(tokio::sync::Semaphore::new(m["ScalingConfig"]["MaximumConcurrency"].as_u64().unwrap_or(5).min(20) as usize));
        while !*stop.borrow() {
            let slot = slots.clone().acquire_owned().await.unwrap();
            let mut batch: Vec<Value> = vec![];
            let mut until = None;
            loop {
                let ask = json!({"QueueUrl": url, "MaxNumberOfMessages": (size - batch.len()).min(10), "WaitTimeSeconds": 1, "AttributeNames": ["All"], "MessageAttributeNames": ["All"]});
                let Ok(found) = self.targets.sqs.call("ReceiveMessage", &ask, &scope, "local").await else {
                    // The queue is gone. It may come back under the same name.
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    break;
                };
                for r in found["Messages"].as_array().into_iter().flatten().map(|x| record(x, &arn, region)) {
                    if wanted(&m, &r) { batch.push(r) } else {
                        // Messages that match no filter are deleted, as on AWS.
                        let _ = self.targets.sqs.call("DeleteMessage", &json!({"QueueUrl": url, "ReceiptHandle": r["receiptHandle"]}), &scope, "local").await;
                    }
                }
                if !batch.is_empty() && until.is_none() {
                    until = Some(tokio::time::Instant::now() + window);
                }
                if batch.len() >= size || until.is_some_and(|u| tokio::time::Instant::now() >= u) || (batch.is_empty() && *stop.borrow()) {
                    break;
                }
            }
            if batch.is_empty() {
                continue;
            }
            let (me, m, scope, url) = (self.clone(), m.clone(), scope.clone(), url.clone());
            tokio::spawn(async move {
                let _slot = slot;
                let mut tries = 0;
                let end = loop {
                    match me.round(&m, &batch).await {
                        // Without a free container, try again for a while; after that the messages reappear in the queue.
                        Round::Busy if tries < 20 => {
                            tries += 1;
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                        r => break r,
                    }
                };
                let keep: Vec<String> = match &end {
                    Round::Good => vec![],
                    Round::Bad(ids, _) if !ids.is_empty() => ids.clone(),
                    _ => batch.iter().filter_map(|r| r["messageId"].as_str()).map(String::from).collect(),
                };
                for r in batch.iter().filter(|r| !keep.iter().any(|k| r["messageId"] == k.as_str())) {
                    let _ = me.targets.sqs.call("DeleteMessage", &json!({"QueueUrl": url, "ReceiptHandle": r["receiptHandle"]}), &scope, "local").await;
                }
                me.result(&m, match end { Round::Good => "OK", Round::Busy => "PROBLEM: Function call was throttled", Round::Bad(..) => "PROBLEM: Function call failed" });
            });
        }
    }

    async fn read_stream(self: Arc<Self>, m: Value, stop: tokio::sync::watch::Receiver<bool>) {
        let (id, arn) = (m["UUID"].as_str().unwrap_or("").to_string(), m["EventSourceArn"].as_str().unwrap_or("").to_string());
        let scope = Scope::new("", "us-east-1", "dynamodb");
        let size = m["BatchSize"].as_u64().unwrap_or(100).min(1000);
        let window = Duration::from_secs(m["MaximumBatchingWindowInSeconds"].as_u64().unwrap_or(0));
        let (most, oldest) = (m["MaximumRetryAttempts"].as_i64().unwrap_or(-1), m["MaximumRecordAgeInSeconds"].as_i64().unwrap_or(-1));
        let read = |at: &str| self.dynamo.streams("GetRecords", &json!({"ShardIterator": at, "Limit": size}), &scope);
        while !*stop.borrow() {
            let at = self.kv.get(POSITION, &id).ok().flatten().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
            let mut found = read(&at);
            if !window.is_zero() && let Ok(f) = &found && let n @ 1.. = f["Records"].as_array().map_or(0, Vec::len) && (n as u64) < size {
                tokio::time::sleep(window).await;
                found = read(&at);
            }
            let Ok(found) = found else {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            };
            let all = found["Records"].as_array().cloned().unwrap_or_default();
            let Some(last) = all.last().and_then(|r| r["dynamodb"]["SequenceNumber"].as_str()).map(String::from) else {
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            };
            // Batches still to do. A failed one may be split in two.
            let mut todo: Vec<Vec<Value>> = vec![all.into_iter().map(|mut r| { r["eventSourceARN"] = json!(arn); r }).filter(|r| wanted(&m, r)).collect()];
            todo.retain(|b| !b.is_empty());
            let mut tries = 0;
            while let Some(batch) = todo.pop() {
                if *stop.borrow() {
                    return;
                }
                let first = |b: &[Value]| b[0]["dynamodb"]["SequenceNumber"].as_str().unwrap_or("").to_string();
                match self.round(&m, &batch).await {
                    Round::Good => {
                        tries = 0;
                        self.result(&m, "OK");
                    }
                    Round::Busy => {
                        todo.push(batch);
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                    Round::Bad(ids, why) => {
                        self.result(&m, "PROBLEM: Function call failed");
                        tries += 1;
                        // Everything from the first failed record on is tried again.
                        let from = batch.iter().position(|r| ids.iter().any(|i| r["dynamodb"]["SequenceNumber"] == i.as_str())).unwrap_or(0);
                        let rest = batch[from..].to_vec();
                        let age = now_ms() - (rest[0]["dynamodb"]["ApproximateCreationDateTime"].as_f64().unwrap_or(0.0) * 1000.0) as i64;
                        if (most >= 0 && tries > most) || (oldest >= 0 && age > oldest * 1000) {
                            if m["BisectBatchOnFunctionError"] == true && rest.len() > 1 && (oldest < 0 || age <= oldest * 1000) {
                                // Halving does not use up retries.
                                tries = 0;
                                let (a, b) = rest.split_at(rest.len() / 2);
                                todo.push(b.to_vec());
                                todo.push(a.to_vec());
                                continue;
                            }
                            tries = 0;
                            if let Some(to) = m["DestinationConfig"]["OnFailure"]["Destination"].as_str() {
                                let end = rest.last().unwrap();
                                let note = json!({"version": "1.0", "timestamp": iso(now_ms()), "requestContext": {"requestId": uuid::Uuid::new_v4().to_string(), "functionArn": m["FunctionArn"], "condition": if most >= 0 { "RetryAttemptsExhausted" } else { "RecordAgeExceeded" }, "approximateInvokeCount": most.max(0) + 1},
                                    "responseContext": {"statusCode": 200, "executedVersion": "$LATEST", "functionError": "Unhandled"}, "DDBStreamBatchInfo": {"shardId": "shardId-00000000000000000001-00000001", "startSequenceNumber": first(&rest), "endSequenceNumber": end["dynamodb"]["SequenceNumber"], "batchSize": rest.len(), "streamArn": arn}});
                                if let Err(e) = self.targets.send(to, &note.to_string(), Extra::default()) {
                                    println!("lambda destination {to} failed: {e}");
                                }
                            }
                            println!("lambda gave up on {} stream records: {}", rest.len(), why.chars().take(200).collect::<String>());
                        } else {
                            if let Ok(i) = self.iterator(&arn, "AT_SEQUENCE_NUMBER", Some(&first(&rest))) && todo.is_empty() && from > 0 {
                                let _ = self.kv.put(POSITION, &id, &json!(i));
                            }
                            todo.push(rest);
                            tokio::time::sleep(Duration::from_millis(250 * (1 << tries.min(6)))).await;
                        }
                    }
                }
            }
            if self.kv.get(SOURCE, &id).ok().flatten().is_some() && let Ok(i) = self.iterator(&arn, "AFTER_SEQUENCE_NUMBER", Some(&last)) {
                let _ = self.kv.put(POSITION, &id, &json!(i));
            }
        }
    }
}

/// An SQS message the way functions see it.
fn record(x: &Value, arn: &str, region: &str) -> Value {
    let attributes: serde_json::Map<_, _> = x["MessageAttributes"].as_object().into_iter().flatten().map(|(k, a)| {
        let mut v = json!({"stringListValues": [], "binaryListValues": [], "dataType": a["DataType"]});
        for (to, from) in [("stringValue", "StringValue"), ("binaryValue", "BinaryValue")] {
            if !a[from].is_null() {
                v[to] = a[from].clone();
            }
        }
        (k.clone(), v)
    }).collect();
    let mut r = json!({"messageId": x["MessageId"], "receiptHandle": x["ReceiptHandle"], "body": x["Body"], "attributes": x["Attributes"], "messageAttributes": attributes, "md5OfBody": x["MD5OfBody"], "eventSource": "aws:sqs", "eventSourceARN": arn, "awsRegion": region});
    if !x["MD5OfMessageAttributes"].is_null() {
        r["md5OfMessageAttributes"] = x["MD5OfMessageAttributes"].clone();
    }
    r
}

/// Applies a mapping's filters. A queue message's body is read as JSON when it is JSON.
fn wanted(m: &Value, r: &Value) -> bool {
    let Some(filters) = m["FilterCriteria"]["Filters"].as_array().filter(|f| !f.is_empty()) else { return true };
    let mut r = r.clone();
    if let Some(v) = r["body"].as_str().and_then(|b| serde_json::from_str::<Value>(b).ok()).filter(|v| v.is_object()) {
        r["body"] = v;
    }
    filters.iter().filter_map(|f| serde_json::from_str(f["Pattern"].as_str()?).ok()).any(|p| pattern::matches(&p, &r))
}
