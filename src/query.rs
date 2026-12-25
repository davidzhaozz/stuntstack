//! The older request format used by SNS, IAM and others: form fields in, XML out.
use crate::{error::{AwsError, Result}, util::parse_form, xml::escape};
use axum::{body::{Body, to_bytes}, http::{Request, Response}};
use serde_json::{Map, Value, json};

/// Reads the action and its input, turning `A.member.1.B` into nested values.
pub async fn read(req: Request<Body>) -> Result<(String, Value)> {
    let query = req.uri().query().unwrap_or("").to_string();
    let body = to_bytes(req.into_body(), 8 << 20).await.map_err(|_| AwsError::new(413, "RequestEntityTooLarge", "The request is too large"))?;
    let form = std::str::from_utf8(&body).ok().and_then(|b| parse_form(&format!("{query}&{b}")))
        .ok_or_else(|| AwsError::new(400, "MalformedQueryString", "The request is not valid form data"))?;
    let v = nest(&form);
    let action = v["Action"].as_str().ok_or_else(|| AwsError::new(400, "MissingAction", "The request must contain the parameter Action"))?;
    Ok((action.to_string(), v))
}

fn nest(form: &[(String, String)]) -> Value {
    let mut root = json!({});
    for (k, v) in form {
        let mut at = &mut root;
        // Real requests are shallow; the limit keeps a strange one from nesting without end.
        for part in k.splitn(16, '.') {
            if !at.is_object() {
                *at = json!({});
            }
            at = &mut at[part];
        }
        *at = json!(v);
    }
    shape(root)
}

fn shape(v: Value) -> Value {
    let Value::Object(mut o) = v else { return v };
    let numbered = |v: Value| -> Vec<Value> {
        let mut items: Vec<(u64, Value)> = match v {
            Value::Object(o) => o.into_iter().map(|(k, v)| (k.parse().unwrap_or(u64::MAX), shape(v))).collect(),
            _ => vec![],
        };
        items.sort_by_key(|i| i.0);
        items.into_iter().map(|i| i.1).collect()
    };
    if o.len() == 1 && let Some(items) = o.remove("member") {
        return Value::Array(numbered(items));
    }
    if o.len() == 1 && let Some(items) = o.remove("entry") {
        let pairs = numbered(items).into_iter().filter_map(|mut e| {
            let key = e["key"].as_str().or(e["Name"].as_str())?.to_string();
            let value = if e["value"].is_null() { e["Value"].take() } else { e["value"].take() };
            // An empty value may be left out altogether.
            Some((key, if value.is_null() { json!("") } else { value }))
        });
        return Value::Object(pairs.collect());
    }
    Value::Object(o.into_iter().map(|(k, v)| (k, shape(v))).collect())
}

/// Marks an object whose keys are data, which XML writes as a list of entries.
pub fn map(m: Map<String, Value>) -> Value {
    json!({"$map": m})
}

fn xml(v: &Value) -> String {
    match v {
        Value::Object(o) => match o.get("$map") {
            Some(m) => m.as_object().unwrap().iter().map(|(k, v)| format!("<entry><key>{}</key><value>{}</value></entry>", escape(k), xml(v))).collect(),
            None => o.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| format!("<{k}>{}</{k}>", xml(v))).collect(),
        },
        Value::Array(a) => a.iter().map(|v| format!("<member>{}</member>", xml(v))).collect(),
        Value::String(s) => escape(s),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub fn reply(action: &str, namespace: &str, request_id: &str, v: &Value) -> Response<Body> {
    Response::builder().header("content-type", "text/xml").body(Body::from(format!(
        "<{action}Response xmlns=\"{namespace}\"><{action}Result>{}</{action}Result><ResponseMetadata><RequestId>{request_id}</RequestId></ResponseMetadata></{action}Response>", xml(v)
    ))).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_form_fields() {
        let form = parse_form("Name=n&Tags.member.2.Key=b&Tags.member.1.Key=a&Attributes.entry.1.key=k&Attributes.entry.1.value=v&M.entry.1.Name=x&M.entry.1.Value.DataType=String&Name.oops=1").unwrap();
        assert_eq!(nest(&form), json!({"Name": {"oops": "1"}, "Tags": [{"Key": "a"}, {"Key": "b"}], "Attributes": {"k": "v"}, "M": {"x": {"DataType": "String"}}}));
        nest(&[(".".repeat(200_000), "x".into())]);
    }
    #[test]
    fn xml_output() {
        assert_eq!(xml(&json!({"A": map(json!({"k": "<"}).as_object().unwrap().clone()), "B": [{"C": 1}], "D": null})), "<A><entry><key>k</key><value>&lt;</value></entry></A><B><member><C>1</C></member></B>");
    }
}
