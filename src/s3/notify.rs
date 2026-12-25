//! Bucket notifications: tells queues, topics, functions and EventBridge about changes to objects.
use super::store::{Object, Store};
use crate::{
    error::{AwsError, Result}, targets::Extra,
    util::{iso, now_ms, url_encode},
    xml::{self, child, elements},
};
use serde_json::{Value, json};

const KINDS: &[(&str, &str)] = &[("QueueConfiguration", "Queue"), ("TopicConfiguration", "Topic"), ("CloudFunctionConfiguration", "CloudFunction")];

/// Checks a notification configuration, and lets queues and topics know that it works.
pub fn check(store: &Store, bucket: &str, text: &str) -> Result<()> {
    let bad = |m: String| AwsError::new(400, "InvalidArgument", m);
    let doc = xml::parse(text)?;
    let Some(targets) = store.targets.get() else { return Ok(()) };
    let mut test = vec![];
    for (kind, to) in KINDS {
        for c in elements(doc.root_element(), kind) {
            let arn = child(c, to).unwrap_or("");
            if !targets.exists(arn) {
                return Err(bad(format!("Unable to validate the following destination configurations: {arn}")));
            }
            let mut events = elements(c, "Event").filter_map(|e| e.text()).peekable();
            if events.peek().is_none() {
                return Err(bad("A notification needs at least one event".into()));
            }
            for e in events {
                let known = ["ObjectCreated:", "ObjectRemoved:", "ObjectTagging:", "ObjectRestore:"].iter().any(|p| e.strip_prefix("s3:").is_some_and(|e| e.starts_with(p)));
                if !known {
                    return Err(AwsError::not_implemented(format!("The S3 event {e}")));
                }
            }
            if elements(c, "FilterRule").any(|r| !matches!(child(r, "Name").map(str::to_lowercase).as_deref(), Some("prefix" | "suffix"))) {
                return Err(bad("filter rule name must be either prefix or suffix".into()));
            }
            if !arn.contains(":lambda:") {
                test.push(arn.to_string());
            }
        }
    }
    for arn in test {
        let m = json!({"Service": "Amazon S3", "Event": "s3:TestEvent", "Time": iso(now_ms()), "Bucket": bucket, "RequestId": uuid::Uuid::new_v4().simple().to_string(), "HostId": "local"});
        let _ = targets.send(&arn, &m.to_string(), Extra::default());
    }
    Ok(())
}

/// Reports a change, such as `ObjectCreated:Put`. Problems are printed, since the change itself has succeeded.
pub fn send(store: &Store, (bucket, account): (&str, &str), event: &str, key: &str, o: Option<&Object>, version: Option<&str>) {
    let Some(targets) = store.targets.get() else { return };
    let Ok(Some(text)) = store.config(bucket, "notification") else { return };
    let Ok(doc) = xml::parse(&text) else { return };
    let region = store.bucket(bucket).map(|b| if b.region.is_empty() { "us-east-1".into() } else { b.region }).unwrap_or("us-east-1".into());
    let (request, sequencer) = (uuid::Uuid::new_v4().simple().to_string().to_uppercase(), format!("{:018X}", now_ms() as u64 * 1000));
    let version = version.filter(|v| *v != "null");
    for (kind, to) in KINDS {
        for c in elements(doc.root_element(), kind) {
            let wants = elements(c, "Event").filter_map(|e| e.text()?.strip_prefix("s3:")).any(|e| e == event || e.strip_suffix('*').is_some_and(|p| event.starts_with(p)));
            let fits = elements(c, "FilterRule").all(|r| {
                let v = child(r, "Value").unwrap_or("");
                if child(r, "Name").is_some_and(|n| n.eq_ignore_ascii_case("prefix")) { key.starts_with(v) } else { key.ends_with(v) }
            });
            if !wants || !fits {
                continue;
            }
            // Keys are encoded the way web forms are.
            let mut object = json!({"key": key.split('/').map(url_encode).collect::<Vec<_>>().join("/").replace("%20", "+")});
            if let Some(o) = o {
                (object["size"], object["eTag"]) = (json!(o.size), json!(o.etag));
            }
            if let Some(v) = version {
                object["versionId"] = json!(v);
            }
            object["sequencer"] = json!(sequencer);
            let r = json!({"Records": [{
                "eventVersion": "2.1", "eventSource": "aws:s3", "awsRegion": region, "eventTime": iso(now_ms()), "eventName": event, "userIdentity": {"principalId": "LOCAL"}, "requestParameters": {"sourceIPAddress": "127.0.0.1"},
                "responseElements": {"x-amz-request-id": request, "x-amz-id-2": "local"},
                "s3": {"s3SchemaVersion": "1.0", "configurationId": child(c, "Id").unwrap_or(""), "bucket": {"name": bucket, "ownerIdentity": {"principalId": "LOCAL"}, "arn": format!("arn:aws:s3:::{bucket}")}, "object": object}
            }]});
            let arn = child(c, to).unwrap_or("");
            if let Err(e) = targets.send(arn, &r.to_string(), Extra::default()) {
                println!("s3 could not notify {arn}: {e}");
            }
        }
    }
    if elements(doc.root_element(), "EventBridgeConfiguration").next().is_some() && let Some(bus) = targets.events.get() {
        let (kind, reason) = match event {
            "ObjectCreated:Put" => ("Object Created", "PutObject"),
            "ObjectCreated:Copy" => ("Object Created", "CopyObject"),
            "ObjectCreated:CompleteMultipartUpload" => ("Object Created", "CompleteMultipartUpload"),
            "ObjectTagging:Put" => ("Object Tags Added", ""),
            "ObjectTagging:Delete" => ("Object Tags Deleted", ""),
            "ObjectRestore:Post" => ("Object Restore Initiated", ""),
            "ObjectRestore:Completed" => ("Object Restore Completed", ""),
            _ => ("Object Deleted", "DeleteObject"),
        };
        let mut object = json!({"key": key});
        if let Some(o) = o {
            (object["size"], object["etag"]) = (json!(o.size), json!(o.etag));
        }
        if let Some(v) = version {
            object["version-id"] = json!(v);
        }
        object["sequencer"] = json!(sequencer);
        let mut d: Value = json!({"version": "0", "bucket": {"name": bucket}, "object": object, "request-id": request, "requester": account, "source-ip-address": "127.0.0.1"});
        if !reason.is_empty() {
            d["reason"] = json!(reason);
        }
        if kind == "Object Deleted" {
            d["deletion-type"] = json!(if event.ends_with("MarkerCreated") { "Delete Marker Created" } else { "Permanently Deleted" });
        }
        bus.from_service(&format!("arn:aws:events:{region}:{account}:event-bus/default"), "aws.s3", kind, json!([format!("arn:aws:s3:::{bucket}")]), d);
    }
}
