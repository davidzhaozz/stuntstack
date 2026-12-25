//! Sends something to whatever an ARN names. Services here use it to reach each other.
use crate::{events::Events, lambda::Lambda, sns::Sns, sqs::{Outgoing, Sqs}};
use serde_json::{Value, json};
use std::sync::{Arc, OnceLock};

pub struct Targets {
    pub sqs: Arc<Sqs>,
    // These are filled in at startup, since they also need this.
    pub sns: OnceLock<Arc<Sns>>,
    pub events: OnceLock<Arc<Events>>,
    pub lambda: OnceLock<Arc<Lambda>>,
    pub ecs: OnceLock<Arc<crate::ecs::Ecs>>,
    pub sfn: OnceLock<Arc<crate::sfn::Sfn>>,
}

#[derive(Default)]
pub struct Extra<'a> {
    pub group: Option<&'a str>,
    /// SQS and SNS message attributes.
    pub attributes: Option<&'a Value>,
    /// What to call the sender in an EventBridge event: its source and detail type.
    pub event: Option<(&'a str, &'a str)>,
}

impl Targets {
    pub fn new(sqs: Arc<Sqs>) -> Arc<Targets> {
        Arc::new(Targets { sqs, sns: OnceLock::new(), events: OnceLock::new(), lambda: OnceLock::new(), ecs: OnceLock::new(), sfn: OnceLock::new() })
    }

    pub fn supported(arn: &str) -> bool {
        ["arn:aws:sqs:", "arn:aws:sns:", "arn:aws:lambda:"].iter().any(|p| arn.starts_with(p)) || (arn.starts_with("arn:aws:states:") && arn.contains(":stateMachine:")) || (arn.starts_with("arn:aws:events:") && arn.contains(":event-bus/"))
    }

    /// Whether something with this ARN is there to receive messages.
    pub fn exists(&self, arn: &str) -> bool {
        match arn.split(':').nth(2).unwrap_or("") {
            "sqs" => self.sqs.queue(arn).is_ok(),
            "sns" => self.sns.get().is_some_and(|s| s.topic(arn).is_ok()),
            "lambda" => self.lambda.get().is_some_and(|l| l.exists(arn)),
            "states" => self.sfn.get().is_some_and(|s| s.exists(arn)),
            _ => false,
        }
    }

    /// Hands the message over. Lambda functions run afterwards, with their own retries.
    pub fn send(&self, arn: &str, body: &str, x: Extra) -> Result<(), String> {
        let off = || "this service has not started yet".to_string();
        match arn.split(':').nth(2).unwrap_or("") {
            "sqs" => {
                // FIFO queues need a group; senders without one use their own.
                let group = x.group.or(arn.ends_with(".fifo").then_some("default"));
                let q = self.sqs.queue(arn).map_err(|e| e.message)?;
                let hash = arn.ends_with(".fifo").then(|| uuid::Uuid::new_v4().to_string());
                self.sqs.send(&q, Outgoing { body, group, attributes: x.attributes, dedup: hash.as_deref(), ..Default::default() }).map(drop).map_err(|e| e.message)
            }
            "sns" => {
                let mut m = json!({"Message": body});
                if let Some(g) = x.group.or(arn.ends_with(".fifo").then_some("default")) {
                    m["MessageGroupId"] = json!(g);
                    m["MessageDeduplicationId"] = json!(uuid::Uuid::new_v4().to_string());
                }
                if let Some(a) = x.attributes {
                    m["MessageAttributes"] = a.clone();
                }
                self.sns.get().ok_or_else(off)?.publish(arn, &m).map(drop).map_err(|e| e.message)
            }
            "lambda" => self.lambda.get().ok_or_else(off)?.later(arn, body.to_string().into()).map(drop).map_err(|e| e.message),
            "states" => self.sfn.get().ok_or_else(off)?.from_event(arn, body),
            "events" => {
                let (source, kind) = x.event.unwrap_or(("stuntstack", "Event"));
                self.events.get().ok_or_else(off)?.from_service(arn, source, kind, json!([]), serde_json::from_str(body).unwrap_or(json!({"body": body})));
                Ok(())
            }
            other => Err(format!("sending to {other} is not supported yet")),
        }
    }
}
