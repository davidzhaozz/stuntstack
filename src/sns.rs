//! SNS: topics that deliver to queues and web addresses. Email and SMS are only recorded.
use crate::{
    Scope,
    error::{AwsError, Result, err},
    kv::Kv,
    pattern, query,
    recent::Recent,
    sqs::{Outgoing, Sqs},
    targets::Targets,
    util::{iso, now_ms, reach, url_encode},
};
use axum::{body::Body, http::{Request, Response}};
use serde_json::{Map, Value, json};
use sha2::Digest;
use std::{collections::HashMap, sync::{Arc, Mutex, atomic::{AtomicU64, Ordering::SeqCst}}, time::Duration};

const TOPIC: &str = "sns-topic";
const SUB: &str = "sns-subscription";
const NS: &str = "https://sns.amazonaws.com/doc/2010-03-31/";
const MAX_BYTES: usize = 256 << 10;

pub struct Sns {
    kv: Arc<Kv>,
    sqs: Arc<Sqs>,
    targets: Arc<Targets>,
    http: reqwest::Client,
    in_container: bool,
    /// This emulator's address, for confirmation links.
    base: String,
    pub recent: Recent,
    /// Recent FIFO deduplication IDs: when, message ID, sequence number.
    seen: Mutex<HashMap<String, (i64, String, String)>>,
    sequence: AtomicU64,
}

fn invalid(m: impl std::fmt::Display) -> AwsError {
    AwsError::new(400, "InvalidParameter", format!("Invalid parameter: {m}"))
}
fn need<'a>(v: &'a Value, name: &str) -> Result<&'a str> {
    v[name].as_str().filter(|s| !s.is_empty()).ok_or_else(|| invalid(name))
}
fn on(topic: &Value, name: &str) -> bool {
    topic["attributes"][name].as_str().is_some_and(|v| v.eq_ignore_ascii_case("true"))
}

impl Sns {
    pub fn new(kv: Arc<Kv>, targets: Arc<Targets>, in_container: bool, base: String) -> Arc<Sns> {
        let http = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(15)).build().expect("HTTP client");
        // Starting from the clock keeps sequence numbers rising across restarts.
        let sequence = AtomicU64::new(now_ms() as u64 * 1000);
        Arc::new(Sns { kv, sqs: targets.sqs.clone(), targets, http, in_container, base, recent: Recent::default(), seen: Mutex::default(), sequence })
    }

    pub async fn handle(self: &Arc<Self>, req: Request<Body>, scope: Option<&Scope>, request_id: &str) -> Response<Body> {
        let result = match query::read(req).await {
            Ok((action, input)) => self.call(&action, &input, scope).map(|v| query::reply(&action, NS, request_id, &v)),
            Err(e) => Err(e),
        };
        result.unwrap_or_else(|e| e.query_response(request_id))
    }

    pub fn topic(&self, arn: &str) -> Result<Value> {
        self.kv.get(TOPIC, arn)?.ok_or_else(|| AwsError::new(404, "NotFound", "Topic does not exist"))
    }
    fn subscription(&self, arn: &str) -> Result<Value> {
        self.kv.get(SUB, arn)?.ok_or_else(|| AwsError::new(404, "NotFound", "Subscription does not exist"))
    }
    fn subscriptions(&self, topic: &str) -> Result<Vec<Value>> {
        Ok(self.kv.list(SUB)?.into_iter().filter(|s| s["topic"] == topic).collect())
    }

    fn call(self: &Arc<Self>, action: &str, input: &Value, scope: Option<&Scope>) -> Result<Value> {
        // Only links from a confirmation message arrive without a signature.
        let prefix = scope.map_or(String::new(), |s| format!("arn:aws:sns:{}:{}:", s.region, s.account()));
        match action {
            "CreateTopic" => {
                let name = need(input, "Name")?;
                let given = input["Attributes"].as_object().cloned().unwrap_or_default();
                let base = name.strip_suffix(".fifo").unwrap_or(name);
                if name.len() > 256 || base.is_empty() || !base.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
                    return Err(invalid("Topic Name"));
                }
                if name.ends_with(".fifo") != given.get("FifoTopic").and_then(Value::as_str).is_some_and(|v| v.eq_ignore_ascii_case("true")) {
                    return Err(invalid("Fifo Topic names must end with .fifo and must set the FifoTopic attribute to true"));
                }
                let arn = format!("{prefix}{name}");
                match self.kv.get(TOPIC, &arn)? {
                    Some(old) => {
                        if given.iter().any(|(k, v)| old["attributes"][k] != *v) {
                            return Err(invalid("Attributes Reason: Topic already exists with different attributes"));
                        }
                    }
                    None => {
                        let mut t = json!({"arn": arn, "name": name, "attributes": {}, "tags": input["Tags"].as_array().cloned().unwrap_or_default()});
                        for (k, v) in &given {
                            set_topic_attribute(&mut t, k, v.as_str().unwrap_or(""), true)?;
                        }
                        self.kv.put(TOPIC, &arn, &t)?;
                    }
                }
                Ok(json!({"TopicArn": arn}))
            }
            "DeleteTopic" => {
                let arn = need(input, "TopicArn")?;
                self.kv.delete(TOPIC, arn)?;
                for s in self.subscriptions(arn)? {
                    self.kv.delete(SUB, s["arn"].as_str().unwrap())?;
                }
                Ok(json!({}))
            }
            "ListTopics" => {
                let all = self.kv.list(TOPIC)?.iter().filter_map(|t| t["arn"].as_str()).filter(|a| a.starts_with(&prefix)).map(|a| json!({"TopicArn": a})).collect();
                page("Topics", all, input)
            }
            "GetTopicAttributes" => {
                let t = self.topic(need(input, "TopicArn")?)?;
                let arn = t["arn"].as_str().unwrap();
                let subs = self.subscriptions(arn)?;
                let confirmed = subs.iter().filter(|s| s["token"].is_null()).count();
                let policy = r#"{"http":{"defaultHealthyRetryPolicy":{"minDelayTarget":20,"maxDelayTarget":20,"numRetries":3,"numMaxDelayRetries":0,"numNoDelayRetries":0,"numMinDelayRetries":0,"backoffFunction":"linear"},"disableSubscriptionOverrides":false}}"#;
                let mut a = json!({
                    "TopicArn": arn, "Owner": arn.split(':').nth(4), "DisplayName": "", "SubscriptionsConfirmed": confirmed.to_string(),
                    "SubscriptionsPending": (subs.len() - confirmed).to_string(), "SubscriptionsDeleted": "0", "EffectiveDeliveryPolicy": policy
                }).as_object().unwrap().clone();
                a.extend(t["attributes"].as_object().unwrap().clone());
                Ok(json!({"Attributes": query::map(a)}))
            }
            "SetTopicAttributes" => {
                let mut t = self.topic(need(input, "TopicArn")?)?;
                set_topic_attribute(&mut t, need(input, "AttributeName")?, input["AttributeValue"].as_str().unwrap_or(""), false)?;
                self.kv.put(TOPIC, t["arn"].as_str().unwrap(), &t)?;
                Ok(json!({}))
            }
            "Subscribe" => self.subscribe(input),
            "ConfirmSubscription" => {
                let (topic, token) = (need(input, "TopicArn")?, need(input, "Token")?);
                let mut s = self.subscriptions(topic)?.into_iter().find(|s| s["token"] == token || s["confirmed_with"] == token).ok_or_else(|| invalid("Token"))?;
                if s["token"] == token {
                    s["confirmed_with"] = s["token"].take();
                    self.kv.put(SUB, s["arn"].as_str().unwrap(), &s)?;
                }
                Ok(json!({"SubscriptionArn": s["arn"]}))
            }
            "Unsubscribe" => {
                self.kv.delete(SUB, need(input, "SubscriptionArn")?)?;
                Ok(json!({}))
            }
            "ListSubscriptions" => page("Subscriptions", self.kv.list(SUB)?.iter().filter(|s| s["topic"].as_str().unwrap_or("").starts_with(&prefix)).map(listing).collect(), input),
            "ListSubscriptionsByTopic" => {
                let t = self.topic(need(input, "TopicArn")?)?;
                page("Subscriptions", self.subscriptions(t["arn"].as_str().unwrap())?.iter().map(listing).collect(), input)
            }
            "GetSubscriptionAttributes" => {
                let s = self.subscription(need(input, "SubscriptionArn")?)?;
                let mut a = json!({
                    "SubscriptionArn": s["arn"], "TopicArn": s["topic"], "Protocol": s["protocol"], "Endpoint": s["endpoint"], "Owner": s["topic"].as_str().unwrap().split(':').nth(4),
                    "PendingConfirmation": (!s["token"].is_null()).to_string(), "ConfirmationWasAuthenticated": "true", "RawMessageDelivery": "false"
                }).as_object().unwrap().clone();
                let own = s["attributes"].as_object().unwrap();
                if own.contains_key("FilterPolicy") {
                    a.insert("FilterPolicyScope".into(), json!("MessageAttributes"));
                }
                a.extend(own.clone());
                Ok(json!({"Attributes": query::map(a)}))
            }
            "SetSubscriptionAttributes" => {
                let mut s = self.subscription(need(input, "SubscriptionArn")?)?;
                self.set_subscription_attribute(&mut s, need(input, "AttributeName")?, input["AttributeValue"].as_str().unwrap_or(""))?;
                self.kv.put(SUB, s["arn"].as_str().unwrap(), &s)?;
                Ok(json!({}))
            }
            "Publish" => {
                if input["PhoneNumber"].is_string() {
                    let id = uuid::Uuid::new_v4().to_string();
                    self.recent.add(&id, json!({"topic": null, "at": iso(now_ms()), "message": need(input, "Message")?, "subject": null}));
                    self.recent.delivered(&id, &format!("sms {}", input["PhoneNumber"].as_str().unwrap()), None, None);
                    return Ok(json!({"MessageId": id}));
                }
                let arn = input["TopicArn"].as_str().or(input["TargetArn"].as_str()).ok_or_else(|| invalid("TopicArn or TargetArn Reason: no value for required parameter"))?;
                if arn.contains(":endpoint/") {
                    return Err(AwsError::not_implemented("Sending to a mobile push endpoint"));
                }
                self.publish(arn, input)
            }
            "PublishBatch" => {
                let arn = need(input, "TopicArn")?;
                self.topic(arn)?;
                let entries = input["PublishBatchRequestEntries"].as_array().filter(|e| !e.is_empty()).ok_or_else(|| AwsError::new(400, "EmptyBatchRequest", "The batch request doesn't contain any entries."))?;
                if entries.len() > 10 {
                    return err(400, "TooManyEntriesInBatchRequest", "The batch request contains more entries than permissible.");
                }
                let mut ids: Vec<_> = entries.iter().map(|e| e["Id"].as_str().unwrap_or("")).collect();
                ids.sort();
                ids.dedup();
                if ids.len() < entries.len() {
                    return err(400, "BatchEntryIdsNotDistinct", "Two or more batch entries in the request have the same Id.");
                }
                if entries.iter().map(|e| e["Message"].as_str().map_or(0, str::len)).sum::<usize>() > MAX_BYTES {
                    return err(400, "BatchRequestTooLong", "The length of all the batch messages put together is more than the limit.");
                }
                let (mut good, mut bad) = (vec![], vec![]);
                for e in entries {
                    match self.publish(arn, e) {
                        Ok(mut v) => {
                            v["Id"] = e["Id"].clone();
                            good.push(v);
                        }
                        Err(x) => bad.push(json!({"Id": e["Id"], "Code": x.code, "Message": x.message, "SenderFault": x.status < 500})),
                    }
                }
                Ok(json!({"Successful": good, "Failed": bad}))
            }
            "ListTagsForResource" => Ok(json!({"Tags": self.tagged(input)?["tags"]})),
            "TagResource" | "UntagResource" => {
                let mut t = self.tagged(input)?;
                let new = input["Tags"].as_array().cloned().unwrap_or_default();
                let gone: Vec<&Value> = new.iter().map(|t| &t["Key"]).chain(input["TagKeys"].as_array().into_iter().flatten()).collect();
                let tags = t["tags"].as_array_mut().unwrap();
                tags.retain(|t| !gone.contains(&&t["Key"]));
                tags.extend(new.iter().cloned());
                self.kv.put(TOPIC, t["arn"].as_str().unwrap(), &t)?;
                Ok(json!({}))
            }
            _ => Err(AwsError::not_implemented(format!("sns:{action}"))),
        }
    }

    fn tagged(&self, input: &Value) -> Result<Value> {
        self.topic(need(input, "ResourceArn")?).map_err(|_| AwsError::new(404, "ResourceNotFound", "Resource does not exist"))
    }

    fn set_subscription_attribute(&self, s: &mut Value, name: &str, value: &str) -> Result<()> {
        match name {
            "RawMessageDelivery" if !matches!(value.to_lowercase().as_str(), "true" | "false") => return Err(invalid("RawMessageDelivery")),
            "FilterPolicyScope" if !matches!(value, "MessageAttributes" | "MessageBody") => return Err(invalid("FilterPolicyScope")),
            "FilterPolicy" if !matches!(value, "" | "{}") => {
                let p: Value = serde_json::from_str(value).map_err(|_| invalid("FilterPolicy: failed to parse JSON"))?;
                pattern::validate(&p).map_err(|e| invalid(format!("FilterPolicy: {e}")))?;
            }
            "RedrivePolicy" if !value.is_empty() => {
                let p: Value = serde_json::from_str(value).unwrap_or_default();
                p["deadLetterTargetArn"].as_str().filter(|a| a.starts_with("arn:aws:sqs:")).ok_or_else(|| invalid("RedrivePolicy: deadLetterTargetArn must be an SQS queue"))?;
            }
            "RawMessageDelivery" | "FilterPolicyScope" | "FilterPolicy" | "RedrivePolicy" | "DeliveryPolicy" | "SubscriptionRoleArn" => {}
            _ => return Err(invalid("AttributeName")),
        }
        let a = s["attributes"].as_object_mut().unwrap();
        if value.is_empty() || (name == "FilterPolicy" && value == "{}") { a.remove(name); } else { a.insert(name.into(), json!(value)); }
        Ok(())
    }

    fn subscribe(self: &Arc<Self>, input: &Value) -> Result<Value> {
        let t = self.topic(need(input, "TopicArn")?)?;
        let (arn, protocol, to) = (t["arn"].as_str().unwrap(), need(input, "Protocol")?, input["Endpoint"].as_str().unwrap_or(""));
        let fits = match protocol {
            "sqs" => to.starts_with("arn:aws:sqs:"),
            "http" | "https" => to.starts_with(&format!("{protocol}://")) && to.parse::<reqwest::Url>().is_ok(),
            "lambda" => to.starts_with("arn:aws:lambda:"),
            "email" | "email-json" => to.contains('@'),
            "sms" => !to.is_empty(),
            "firehose" | "application" => return Err(AwsError::not_implemented(format!("The SNS protocol {protocol}"))),
            _ => return Err(invalid(format!("Invalid protocol type: {protocol}"))),
        };
        if !fits {
            return Err(invalid(format!("Endpoint Reason: it does not fit the protocol {protocol}")));
        }
        if on(&t, "FifoTopic") && protocol != "sqs" {
            return Err(invalid("Endpoint Reason: FIFO topics can only deliver to SQS queues"));
        }
        if to.ends_with(".fifo") && !on(&t, "FifoTopic") {
            return Err(invalid("Endpoint Reason: FIFO SQS Queues can not be subscribed to standard SNS topics"));
        }
        let mut s = match self.subscriptions(arn)?.into_iter().find(|s| s["protocol"] == protocol && s["endpoint"] == to) {
            Some(old) => old,
            None => json!({"arn": format!("{arn}:{}", uuid::Uuid::new_v4()), "topic": arn, "protocol": protocol, "endpoint": to, "attributes": {}, "token": null}),
        };
        let is_new = self.kv.get(SUB, s["arn"].as_str().unwrap())?.is_none();
        for (k, v) in input["Attributes"].as_object().into_iter().flatten() {
            self.set_subscription_attribute(&mut s, k, v.as_str().unwrap_or(""))?;
        }
        if is_new && protocol.starts_with("http") {
            let token = format!("{0}{0}", uuid::Uuid::new_v4().simple());
            s["token"] = json!(token);
            self.ask_to_confirm(&s, &token);
        }
        self.kv.put(SUB, s["arn"].as_str().unwrap(), &s)?;
        let show = s["token"].is_null() || input["ReturnSubscriptionArn"] == "true";
        Ok(json!({"SubscriptionArn": if show { s["arn"].clone() } else { json!("pending confirmation") }}))
    }

    fn ask_to_confirm(self: &Arc<Self>, s: &Value, token: &str) {
        let topic = s["topic"].as_str().unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let body = json!({
            "Type": "SubscriptionConfirmation", "MessageId": id, "Token": token, "TopicArn": topic,
            "Message": format!("You have chosen to subscribe to the topic {topic}.\nTo confirm the subscription, visit the SubscribeURL included in this message."),
            "SubscribeURL": format!("{}/?Action=ConfirmSubscription&TopicArn={}&Token={token}", self.base, url_encode(topic)),
            "Timestamp": iso(now_ms()), "SignatureVersion": "1", "Signature": "LOCAL", "SigningCertURL": format!("{}/none.pem", self.base)
        });
        let (me, s) = (self.clone(), s.clone());
        tokio::spawn(async move { me.post(&s, &id, "SubscriptionConfirmation", body.to_string()).await });
    }

    /// Sends to a web address, trying again a few times as SNS does, but sooner.
    async fn post(&self, s: &Value, id: &str, kind: &str, body: String) -> std::result::Result<(), String> {
        let url = reach(s["endpoint"].as_str().unwrap_or(""), self.in_container)?;
        let raw = kind == "Notification" && on(s, "RawMessageDelivery");
        let mut last = String::new();
        for wait in [0, 1, 2, 4] {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            let mut r = self.http.post(url.clone()).header("content-type", "text/plain; charset=UTF-8").header("user-agent", "Amazon Simple Notification Service Agent")
                .header("x-amz-sns-message-type", kind).header("x-amz-sns-message-id", id).header("x-amz-sns-topic-arn", s["topic"].as_str().unwrap_or(""));
            if kind == "Notification" {
                r = r.header("x-amz-sns-subscription-arn", s["arn"].as_str().unwrap_or(""));
            }
            if raw {
                r = r.header("x-amz-sns-rawdelivery", "true");
            }
            match r.body(body.clone()).send().await {
                Ok(r) if r.status().is_success() => return Ok(()),
                Ok(r) => last = format!("it answered {}", r.status().as_u16()),
                Err(e) => last = format!("it could not be reached{}", if e.is_timeout() { " in time" } else { "" }),
            }
        }
        Err(last)
    }

    pub fn publish(self: &Arc<Self>, arn: &str, m: &Value) -> Result<Value> {
        let t = self.topic(arn)?;
        let text = m["Message"].as_str().filter(|t| !t.is_empty()).ok_or_else(|| invalid("Empty message"))?;
        if text.len() > MAX_BYTES {
            return Err(invalid("Message too long"));
        }
        let subject = m["Subject"].as_str().filter(|s| !s.is_empty());
        if subject.is_some_and(|s| s.chars().count() > 100 || s.contains('\n')) {
            return Err(invalid("Subject"));
        }
        let by_protocol: Option<Value> = if m["MessageStructure"] == "json" {
            let v: Value = serde_json::from_str(text).map_err(|_| invalid("Message Structure - JSON message body failed to parse"))?;
            if !v["default"].is_string() {
                return Err(invalid("Message Structure - No default entry in JSON message body"));
            }
            Some(v)
        } else { None };
        let attributes = m["MessageAttributes"].as_object().cloned().unwrap_or_default();
        for (k, a) in &attributes {
            let kind = a["DataType"].as_str().unwrap_or("");
            let value = if kind.starts_with("Binary") { &a["BinaryValue"] } else { &a["StringValue"] };
            if !["String", "Number", "Binary"].contains(&kind.split('.').next().unwrap_or("")) || value.as_str().is_none_or(str::is_empty) {
                return err(400, "ParameterValueInvalid", format!("The message attribute '{k}' must have a type of String, Number or Binary and a value that is not empty"));
            }
        }

        let fifo = on(&t, "FifoTopic");
        let (group, mut dedup) = (m["MessageGroupId"].as_str(), m["MessageDeduplicationId"].as_str().map(String::from));
        let id = uuid::Uuid::new_v4().to_string();
        let mut out = json!({"MessageId": id});
        if fifo {
            if group.is_none() {
                return Err(invalid("The MessageGroupId parameter is required for FIFO topics"));
            }
            if dedup.is_none() {
                if !on(&t, "ContentBasedDeduplication") {
                    return Err(invalid("The topic should either have ContentBasedDeduplication enabled or MessageDeduplicationId provided explicitly"));
                }
                dedup = Some(hex::encode(sha2::Sha256::digest(text)));
            }
            let sequence = format!("{:020}", 10_000_000_000_000_000_000u64 + self.sequence.fetch_add(1, SeqCst) % 8_000_000_000_000_000_000);
            let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            seen.retain(|_, (at, ..)| now_ms() - *at < 300_000);
            let key = format!("{arn} {}", dedup.as_ref().unwrap());
            if let Some((_, id, sequence)) = seen.get(&key) {
                return Ok(json!({"MessageId": id, "SequenceNumber": sequence}));
            }
            seen.insert(key, (now_ms(), id.clone(), sequence.clone()));
            out["SequenceNumber"] = json!(sequence);
        } else if dedup.is_some() {
            return Err(invalid("MessageDeduplicationId Reason: The request includes MessageDeduplicationId parameter that is not valid for this topic type"));
        }

        let at = iso(now_ms());
        self.recent.add(&id, json!({"topic": arn, "at": at, "message": text, "subject": subject}));
        for s in self.subscriptions(arn)? {
            if !s["token"].is_null() || !wanted(&s, text, &attributes) {
                continue;
            }
            let protocol = s["protocol"].as_str().unwrap();
            let text = by_protocol.as_ref().map_or(text, |v| v[protocol].as_str().or(v["default"].as_str()).unwrap());
            let raw = on(&s, "RawMessageDelivery");
            let body = if raw { text.to_string() } else {
                let mut v = json!({"Type": "Notification", "MessageId": id});
                if fifo {
                    v["SequenceNumber"] = out["SequenceNumber"].clone();
                }
                v["TopicArn"] = json!(arn);
                if let Some(s) = subject {
                    v["Subject"] = json!(s);
                }
                v["Message"] = json!(text);
                v["Timestamp"] = json!(at);
                v["SignatureVersion"] = json!("1");
                v["Signature"] = json!("LOCAL");
                v["SigningCertURL"] = json!(format!("{}/none.pem", self.base));
                v["UnsubscribeURL"] = json!(format!("{}/?Action=Unsubscribe&SubscriptionArn={}", self.base, url_encode(s["arn"].as_str().unwrap())));
                if !attributes.is_empty() {
                    v["MessageAttributes"] = attributes.iter().map(|(k, a)| {
                        let value = if a["StringValue"].is_null() { &a["BinaryValue"] } else { &a["StringValue"] };
                        (k.clone(), json!({"Type": a["DataType"], "Value": value}))
                    }).collect::<Map<_, _>>().into();
                }
                v.to_string()
            };
            let to = s["endpoint"].as_str().unwrap().to_string();
            match protocol {
                "sqs" => {
                    let passed = Value::Object(attributes.clone());
                    let fifo_queue = to.ends_with(".fifo");
                    let sent = self.sqs.queue(&to).and_then(|q| self.sqs.send(&q, Outgoing {
                        body: &body, attributes: raw.then_some(&passed), group, dedup: dedup.as_deref().filter(|_| fifo_queue), ..Default::default()
                    }));
                    let error = sent.err().map(|e| e.message);
                    if error.is_some() {
                        self.dead_letter(&s, &body);
                    }
                    self.recent.delivered(&id, &to, None, error.as_deref());
                }
                "lambda" => {
                    let mut about = json!({"Type": "Notification", "MessageId": id, "TopicArn": arn, "Subject": subject, "Message": text, "Timestamp": at, "SignatureVersion": "1", "Signature": "LOCAL",
                        "SigningCertUrl": format!("{}/none.pem", self.base), "UnsubscribeUrl": format!("{}/?Action=Unsubscribe&SubscriptionArn={}", self.base, url_encode(s["arn"].as_str().unwrap())), "MessageAttributes": {}});
                    for (k, a) in &attributes {
                        about["MessageAttributes"][k] = json!({"Type": a["DataType"], "Value": if a["StringValue"].is_null() { &a["BinaryValue"] } else { &a["StringValue"] }});
                    }
                    let event = json!({"Records": [{"EventSource": "aws:sns", "EventVersion": "1.0", "EventSubscriptionArn": s["arn"], "Sns": about}]}).to_string();
                    let error = self.targets.send(&to, &event, Default::default()).err();
                    if error.is_some() {
                        self.dead_letter(&s, &body);
                    }
                    self.recent.delivered(&id, &to, None, error.as_deref());
                }
                "http" | "https" => {
                    let (me, id) = (self.clone(), id.clone());
                    tokio::spawn(async move {
                        let error = me.post(&s, &id, "Notification", body.clone()).await.err();
                        if error.is_some() {
                            me.dead_letter(&s, &body);
                        }
                        me.recent.delivered(&id, &to, None, error.as_deref());
                    });
                }
                // Nothing leaves this computer; the web interface shows what would have been sent.
                _ => self.recent.delivered(&id, &format!("{protocol} {to} (not really sent)"), None, None),
            }
        }
        Ok(out)
    }

    fn dead_letter(&self, s: &Value, body: &str) {
        let policy: Value = s["attributes"]["RedrivePolicy"].as_str().and_then(|p| serde_json::from_str(p).ok()).unwrap_or_default();
        if let Some(q) = policy["deadLetterTargetArn"].as_str().and_then(|a| self.sqs.queue(a).ok()) {
            let id = uuid::Uuid::new_v4().to_string();
            let fifo = q["name"].as_str().is_some_and(|n| n.ends_with(".fifo"));
            let _ = self.sqs.send(&q, Outgoing { body, group: fifo.then_some("dead-letter"), dedup: fifo.then_some(&id), ..Default::default() });
        }
    }
}

/// Applies a subscription's filter policy.
fn wanted(s: &Value, text: &str, attributes: &Map<String, Value>) -> bool {
    let Some(policy) = s["attributes"]["FilterPolicy"].as_str().and_then(|p| serde_json::from_str(p).ok()) else { return true };
    if s["attributes"]["FilterPolicyScope"] == "MessageBody" {
        return serde_json::from_str(text).is_ok_and(|body| pattern::matches(&policy, &body));
    }
    let values: Map<_, _> = attributes.iter().filter_map(|(k, a)| {
        let text = a["StringValue"].as_str()?;
        let v = match a["DataType"].as_str()? {
            "String.Array" => serde_json::from_str(text).ok()?,
            t if t.starts_with("Number") => serde_json::from_str(text).ok()?,
            _ => json!(text),
        };
        Some((k.clone(), v))
    }).collect();
    pattern::matches(&policy, &Value::Object(values))
}

fn set_topic_attribute(t: &mut Value, name: &str, value: &str, new: bool) -> Result<()> {
    match name {
        "FifoTopic" if new => {}
        "DisplayName" | "Policy" | "DeliveryPolicy" | "ContentBasedDeduplication" | "KmsMasterKeyId" | "SignatureVersion" | "TracingConfig" | "FifoThroughputScope" => {}
        n if n.ends_with("FeedbackRoleArn") || n.ends_with("FeedbackSampleRate") => {}
        _ => return Err(invalid("AttributeName")),
    }
    t["attributes"][name] = json!(value);
    Ok(())
}

fn listing(s: &Value) -> Value {
    json!({
        "SubscriptionArn": if s["token"].is_null() { s["arn"].clone() } else { json!("PendingConfirmation") },
        "Owner": s["topic"].as_str().unwrap_or("").split(':').nth(4), "Protocol": s["protocol"], "Endpoint": s["endpoint"], "TopicArn": s["topic"]
    })
}

fn page(name: &str, all: Vec<Value>, input: &Value) -> Result<Value> {
    let start = match input["NextToken"].as_str() {
        None | Some("") => 0,
        Some(t) => t.parse::<usize>().map_err(|_| invalid("NextToken"))?,
    };
    let next = (start + 100 < all.len()).then(|| (start + 100).to_string());
    Ok(json!({name: all.into_iter().skip(start).take(100).collect::<Vec<_>>(), "NextToken": next}))
}
