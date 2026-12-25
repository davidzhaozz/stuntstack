//! The latest AWS calls made by your code, for the web interface. Kept in memory only, without what was sent.
use crate::{Scope, util};
use axum::{body::{Body, HttpBody, to_bytes}, http::{Request, Response}};
use serde_json::{Value, json};
use std::{collections::VecDeque, sync::Mutex};

const KEEP: usize = 200;
/// Bodies above this size are not looked into.
const PEEK: u64 = 256 << 10;

pub struct Call {
    service: String,
    operation: String,
}

#[derive(Default)]
pub struct Calls(Mutex<(u64, VecDeque<Value>)>);

impl Call {
    /// Names the operation of a request, unless it is not one to AWS.
    pub async fn of(req: Request<Body>) -> (Option<Call>, Request<Body>) {
        let query = util::parse_form(req.uri().query().unwrap_or("")).unwrap_or_default();
        let bearer = req.headers().get("authorization").is_some_and(|a| a.as_bytes().starts_with(b"Bearer "));
        let service = match Scope::of(req.headers(), &query) {
            Some(s) => s.service,
            None if bearer => String::new(),
            None => return (None, req),
        };
        if let Some(op) = req.headers().get("x-amz-target").and_then(|t| t.to_str().ok()?.rsplit('.').next()) {
            return (Some(Call { service, operation: op.into() }), req);
        }
        let form = req.headers().get("content-type").is_some_and(|t| t.as_bytes().starts_with(b"application/x-www-form-urlencoded"));
        // Older protocols name the operation in the body.
        if form && service != "s3" && req.body().size_hint().exact().is_some_and(|n| n <= PEEK) {
            let (head, body) = req.into_parts();
            let body = to_bytes(body, PEEK as usize).await.unwrap_or_default();
            let action = std::str::from_utf8(&body).ok().and_then(util::parse_form).and_then(|f| f.into_iter().find(|(k, _)| k == "Action")).map(|f| f.1);
            let operation = action.unwrap_or_else(|| format!("{} {}", head.method, head.uri.path()));
            return (Some(Call { service, operation }), Request::from_parts(head, Body::from(body)));
        }
        let path = req.uri().path();
        let path = util::url_decode(path).unwrap_or(path.into());
        (Some(Call { service, operation: format!("{} {path}", req.method()) }), req)
    }
}

/// The message in an error reply, whichever format the service uses.
fn reason(body: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(body).ok()?;
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        return ["message", "Message", "errorMessage"].iter().find_map(|k| v[k].as_str()).map(String::from);
    }
    let (_, rest) = text.split_once("<Message>")?;
    let raw = rest.split_once("</Message>")?.0;
    Some(raw.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&#39;", "'").replace("&amp;", "&"))
}

impl Calls {
    pub async fn add(&self, call: Call, answered: &str, ms: u64, res: Response<Body>) -> Response<Body> {
        let status = res.status();
        let (mut error, mut res) = (None, res);
        if status.as_u16() >= 400 && res.body().size_hint().exact().is_some_and(|n| n <= PEEK) {
            let (head, body) = res.into_parts();
            let body = to_bytes(body, PEEK as usize).await.unwrap_or_default();
            error = reason(&body);
            res = Response::from_parts(head, Body::from(body));
        }
        let service = if answered == "unsupported" { &call.service } else { answered };
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        all.0 += 1;
        let entry = json!({"id": all.0, "at": util::iso(util::now_ms()), "service": service, "operation": call.operation, "status": status.as_u16(), "ms": ms, "error": error});
        all.1.push_front(entry);
        all.1.truncate(KEEP);
        res
    }
    pub fn list(&self) -> Value {
        let all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        json!({"total": all.0, "calls": all.1.iter().collect::<Vec<_>>()})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reasons() {
        assert_eq!(reason(br#"{"__type":"X","message":"no such table"}"#).unwrap(), "no such table");
        assert_eq!(reason(b"<Error><Code>A</Code><Message>it&apos;s &lt;gone&gt;</Message></Error>").unwrap(), "it's <gone>");
        assert_eq!(reason(b"nope"), None);
    }
}
