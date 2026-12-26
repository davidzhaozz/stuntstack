//! Calls another service of this emulator the way an outside program would.
use crate::containers::Containers;
use serde_json::Value;
use std::sync::Arc;

pub struct Own {
    http: reqwest::Client,
    base: String,
}

/// The `X-Amz-Target` prefix and JSON version of services that speak AWS's JSON protocol.
pub fn json_service(name: &str) -> Option<(&'static str, &'static str, &'static str)> {
    Some(match name {
        "dynamodb" => ("dynamodb", "DynamoDB_20120810", "1.0"),
        "sqs" => ("sqs", "AmazonSQS", "1.0"),
        "events" | "eventbridge" => ("events", "AWSEvents", "1.1"),
        "states" | "sfn" => ("states", "AWSStepFunctions", "1.0"),
        "logs" | "cloudwatchlogs" => ("logs", "Logs_20140328", "1.1"),
        "secretsmanager" => ("secretsmanager", "secretsmanager", "1.1"),
        "ssm" => ("ssm", "AmazonSSM", "1.1"),
        "kms" => ("kms", "TrentService", "1.1"),
        "ecs" => ("ecs", "AmazonEC2ContainerServiceV20141113", "1.1"),
        "ecr" => ("ecr", "AmazonEC2ContainerRegistry_V20150921", "1.1"),
        _ => return None,
    })
}

pub struct Reply {
    pub status: u16,
    pub headers: axum::http::HeaderMap,
    pub body: bytes::Bytes,
}

impl Own {
    pub fn new(c: &Containers) -> Arc<Own> {
        let http = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).build().expect("HTTP client");
        Arc::new(Own { http, base: format!("http://127.0.0.1:{}", c.port) })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn request(&self, service: &str, region: &str, account: &str, method: &str, path: &str, headers: &[(&str, String)], body: impl Into<reqwest::Body>) -> Result<Reply, String> {
        let r = self.open(service, region, account, method, path, headers, body).await?;
        Ok(Reply { status: r.status().as_u16(), headers: r.headers().clone(), body: r.bytes().await.map_err(|e| e.to_string())? })
    }

    /// The same, but the reply can be read as it comes.
    #[allow(clippy::too_many_arguments)]
    pub async fn open(&self, service: &str, region: &str, account: &str, method: &str, path: &str, headers: &[(&str, String)], body: impl Into<reqwest::Body>) -> Result<reqwest::Response, String> {
        let method = method.parse().map_err(|_| "unknown HTTP method".to_string())?;
        let mut r = self.http.request(method, format!("{}{path}", self.base)).body(body);
        // A caller may bring proof of its own, such as a person's token.
        if !headers.iter().any(|h| h.0.eq_ignore_ascii_case("authorization")) {
            r = r.header("authorization", format!("AWS4-HMAC-SHA256 Credential={account}/20260101/{region}/{service}/aws4_request, SignedHeaders=host, Signature=local"));
        }
        for (k, v) in headers {
            r = r.header(*k, v);
        }
        r.send().await.map_err(|e| e.to_string())
    }

    /// Calls one operation of a service with the older form protocol, and returns its XML.
    pub async fn form(&self, service: &str, op: &str, region: &str, account: &str, input: &Value) -> Result<String, (String, String)> {
        let mut form = format!("Action={op}");
        flatten("", input, &mut form);
        let headers = [("content-type", "application/x-www-form-urlencoded".to_string())];
        let r = self.request(service, region, account, "POST", "/", &headers, form).await.map_err(|e| ("InternalFailure".to_string(), e))?;
        let text = String::from_utf8_lossy(&r.body).into_owned();
        if r.status < 300 {
            return Ok(text);
        }
        let v = |k| crate::xml::first(&text, k).unwrap_or_default();
        Err((v("Code"), v("Message")))
    }

    /// Calls one operation of a JSON service. A refusal comes back as its error code and message.
    pub async fn json(&self, service: &str, op: &str, region: &str, account: &str, input: &Value) -> Result<Value, (String, String)> {
        let (scope, target, version) = json_service(service).ok_or_else(|| ("NotImplemented".to_string(), format!("{service} is not supported here yet")))?;
        let headers = [("x-amz-target", format!("{target}.{op}")), ("content-type", format!("application/x-amz-json-{version}"))];
        let r = self.request(scope, region, account, "POST", "/", &headers, input.to_string()).await.map_err(|e| ("InternalFailure".to_string(), e))?;
        let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
        if r.status < 300 {
            return Ok(v);
        }
        let code = v["__type"].as_str().or(v["code"].as_str()).unwrap_or("InternalFailure");
        Err((code.rsplit('#').next().unwrap_or(code).into(), v["message"].as_str().or(v["Message"].as_str()).unwrap_or("").into()))
    }
}

/// `{"A": [{"B": 1}]}` becomes `&A.member.1.B=1`, and `{"$map": {"k": "v"}}` a list of entries.
fn flatten(at: &str, v: &Value, out: &mut String) {
    let under = |k: &str| if at.is_empty() { k.to_string() } else { format!("{at}.{k}") };
    match v {
        Value::Object(o) if o.contains_key("$map") => {
            for (i, (k, v)) in o["$map"].as_object().into_iter().flatten().enumerate() {
                flatten(&under(&format!("entry.{}.key", i + 1)), &Value::String(k.clone()), out);
                flatten(&under(&format!("entry.{}.value", i + 1)), v, out);
            }
        }
        Value::Object(o) => o.iter().for_each(|(k, v)| flatten(&under(k), v, out)),
        Value::Array(a) => a.iter().enumerate().for_each(|(i, v)| flatten(&under(&format!("member.{}", i + 1)), v, out)),
        Value::Null => {}
        v => {
            let text = v.as_str().map_or_else(|| v.to_string(), String::from);
            out.push_str(&format!("&{}={}", crate::util::url_part(at), crate::util::url_part(&text)));
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    #[test]
    fn form_fields() {
        let mut out = String::new();
        super::flatten("", &json!({"A": [{"B": 1}, {"B": "x y"}], "M": {"$map": {"k": true}}, "N": null}), &mut out);
        assert_eq!(out, "&A.member.1.B=1&A.member.2.B=x%20y&M.entry.1.key=k&M.entry.1.value=true");
    }
}
