//! The JSON that functions behind an HTTP address receive and return. Function URLs and API Gateway share it.
use axum::{body::Body, http::{HeaderMap, HeaderValue, Method, Response}};
use base64::{Engine, prelude::BASE64_STANDARD as B64};
use serde_json::{Map, Value, json};

/// A body as text, or as base64 when it is not text.
pub fn body(headers: &HeaderMap, b: &[u8]) -> (Value, bool) {
    if b.is_empty() {
        return (Value::Null, false);
    }
    let kind = headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
    let texty = kind.is_empty() || kind.starts_with("text/") || ["json", "xml", "javascript", "x-www-form-urlencoded"].iter().any(|k| kind.contains(k));
    match std::str::from_utf8(b) {
        Ok(t) if texty && !headers.contains_key("content-encoding") => (json!(t), false),
        _ => (json!(B64.encode(b)), true),
    }
}

/// What format 2.0 needs to know about a request.
pub struct Request<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub query: &'a str,
    pub headers: &'a HeaderMap,
    pub body: &'a [u8],
    pub route: &'a str,
    pub stage: &'a str,
    pub api: &'a str,
    pub domain: &'a str,
    pub request_id: &'a str,
}

/// What format 1.0 needs. REST APIs and older functions use it.
pub struct One<'a> {
    pub method: &'a str,
    pub resource: &'a str,
    pub path: &'a str,
    pub query: Map<String, Value>,
    pub headers: &'a HeaderMap,
    pub body: &'a [u8],
    pub params: &'a Value,
    pub variables: &'a Value,
    pub authorizer: &'a Value,
    pub stage: &'a str,
    pub api: &'a str,
    pub account: &'a str,
    pub domain: &'a str,
    pub request_id: &'a str,
    pub rest: bool,
}

/// Common headers get their usual capitals back, which HTTP servers here drop.
pub fn proper(k: &str) -> String {
    let known = ["accept", "accept-encoding", "accept-language", "accept-charset", "authorization", "cache-control", "content-type", "content-length", "content-encoding", "cookie", "host", "origin", "pragma", "referer", "upgrade-insecure-requests", "user-agent", "x-forwarded-for", "x-forwarded-port", "x-forwarded-proto", "x-amzn-trace-id"];
    if !known.contains(&k) {
        return k.into();
    }
    k.split('-').map(|w| w[..1].to_uppercase() + &w[1..]).collect::<Vec<_>>().join("-")
}

pub fn request_time(ms: i64) -> String {
    let t = time::OffsetDateTime::from_unix_timestamp(ms / 1000).unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"][u8::from(t.month()) as usize - 1];
    format!("{:02}/{month}/{}:{:02}:{:02}:{:02} +0000", t.day(), t.year(), t.hour(), t.minute(), t.second())
}

pub fn version_one(r: One) -> Value {
    let (mut one, mut many) = (Map::new(), Map::new());
    for (k, v) in r.headers {
        let (k, v) = (proper(k.as_str()), json!(String::from_utf8_lossy(v.as_bytes())));
        many.entry(k.clone()).or_insert(json!([])).as_array_mut().unwrap().push(v.clone());
        one.insert(k, v);
    }
    let last: Map<_, _> = r.query.iter().map(|(k, v)| (k.clone(), v.as_array().and_then(|a| a.last()).cloned().unwrap_or(Value::Null))).collect();
    let none = |m: Value| if m.as_object().is_some_and(|o| !o.is_empty()) { m } else { Value::Null };
    let now = crate::util::now_ms();
    let whole = if r.stage == "$default" { r.path.to_string() } else { format!("/{}{}", r.stage, r.path) };
    let (text, encoded) = body(r.headers, r.body);
    let mut c = json!({
        "resourceId": "local", "resourcePath": r.resource, "httpMethod": r.method, "extendedRequestId": r.request_id, "requestTime": request_time(now), "path": whole, "accountId": r.account, "protocol": "HTTP/1.1", "stage": r.stage,
        "domainPrefix": r.domain.split('.').next(), "requestTimeEpoch": now, "requestId": r.request_id, "domainName": r.domain, "apiId": r.api,
        "identity": {"cognitoIdentityPoolId": null, "accountId": null, "cognitoIdentityId": null, "caller": null, "sourceIp": "127.0.0.1", "principalOrgId": null, "accessKey": null, "cognitoAuthenticationType": null, "cognitoAuthenticationProvider": null, "userArn": null, "userAgent": r.headers.get("user-agent").and_then(|v| v.to_str().ok()), "user": null}
    });
    if !r.authorizer.is_null() {
        c["authorizer"] = r.authorizer.clone();
    }
    let mut e = json!({});
    if !r.rest {
        e["version"] = json!("1.0");
    }
    for (k, v) in [("resource", json!(r.resource)), ("path", json!(if r.rest { r.path.to_string() } else { whole })), ("httpMethod", json!(r.method)), ("headers", json!(one)), ("multiValueHeaders", json!(many)), ("queryStringParameters", none(json!(last))), ("multiValueQueryStringParameters", none(json!(r.query))),
        ("pathParameters", none(r.params.clone())), ("stageVariables", none(r.variables.clone())), ("requestContext", c), ("body", text), ("isBase64Encoded", json!(encoded))] {
        e[k] = v;
    }
    e
}

pub fn version_two(r: &Request) -> Value {
    let mut headers = Map::new();
    for (k, v) in r.headers {
        let v = String::from_utf8_lossy(v.as_bytes());
        match headers.get_mut(k.as_str()) {
            _ if k == "cookie" => {}
            Some(Value::String(old)) => *old = format!("{old},{v}"),
            _ => drop(headers.insert(k.to_string(), json!(v))),
        }
    }
    let cookies: Vec<String> = r.headers.get_all("cookie").iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).map(|c| c.trim().to_string()).filter(|c| !c.is_empty()).collect();
    let mut query: Map<String, Value> = Map::new();
    for (k, v) in crate::util::parse_form(r.query).unwrap_or_default() {
        match query.get_mut(&k) {
            Some(Value::String(old)) => *old = format!("{old},{v}"),
            _ => drop(query.insert(k, json!(v))),
        }
    }
    let now = crate::util::now_ms();
    let (text, encoded) = body(r.headers, r.body);
    let agent = r.headers.get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or("");
    let mut e = json!({
        "version": "2.0", "routeKey": r.route, "rawPath": r.path, "rawQueryString": r.query, "headers": headers,
        "requestContext": {
            "accountId": "anonymous", "apiId": r.api, "domainName": r.domain, "domainPrefix": r.domain.split('.').next(),
            "http": {"method": r.method, "path": r.path, "protocol": "HTTP/1.1", "sourceIp": "127.0.0.1", "userAgent": agent},
            "requestId": r.request_id, "routeKey": r.route, "stage": r.stage, "time": request_time(now), "timeEpoch": now
        },
        "isBase64Encoded": encoded
    });
    if !cookies.is_empty() {
        e["cookies"] = json!(cookies);
    }
    if !query.is_empty() {
        e["queryStringParameters"] = json!(query);
    }
    if !text.is_null() {
        e["body"] = text;
    }
    e
}

pub fn problem(status: u16, message: &str) -> Response<Body> {
    Response::builder().status(status).header("content-type", "application/json").body(Body::from(json!({"message": message}).to_string())).unwrap()
}

/// Turns what a function returned into an HTTP response. `None` means it was not usable.
/// Format 2.0 lets a function return plain data; format 1.0 needs a statusCode.
pub fn response(answer: &[u8], plain: bool) -> Option<Response<Body>> {
    let v: Value = serde_json::from_slice(answer).ok()?;
    if v["statusCode"].is_null() {
        let text = if let Value::String(s) = &v { s.clone() } else { v.to_string() };
        return plain.then(|| Response::builder().header("content-type", "application/json").body(Body::from(text)).unwrap());
    }
    let status = v["statusCode"].as_u64().or(v["statusCode"].as_str().and_then(|s| s.parse().ok()))?;
    let mut r = Response::builder().status(u16::try_from(status).ok()?);
    let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), String::from);
    let mut kind = false;
    let many = v["multiValueHeaders"].as_object();
    for (k, x) in v["headers"].as_object().into_iter().flatten().filter(|(k, _)| many.is_none_or(|m| !m.contains_key(*k))) {
        kind |= k.eq_ignore_ascii_case("content-type");
        // Lengths are worked out again, since the body may be decoded.
        if !k.eq_ignore_ascii_case("content-length") && !k.eq_ignore_ascii_case("transfer-encoding") {
            r = r.header(k, text(x));
        }
    }
    for (k, all) in many.into_iter().flatten() {
        kind |= k.eq_ignore_ascii_case("content-type");
        for x in all.as_array().into_iter().flatten() {
            r = r.header(k, text(x));
        }
    }
    for c in v["cookies"].as_array().into_iter().flatten() {
        r = r.header("set-cookie", text(c));
    }
    if !kind {
        r = r.header("content-type", "application/json");
    }
    let body = match &v["body"] {
        Value::Null => vec![],
        b if v["isBase64Encoded"] == true => B64.decode(b.as_str()?).ok()?,
        b => text(b).into_bytes(),
    };
    r.body(Body::from(body)).ok()
}

/// Reads a streamed response. It may begin with the status and headers, set apart by eight zero bytes.
pub async fn streamed(kind: Option<String>, body: Body) -> Option<Response<Body>> {
    use futures_util::StreamExt;
    if kind.as_deref() != Some("application/vnd.awslambda.http-integration-response") {
        return Response::builder().header("content-type", kind.unwrap_or("application/octet-stream".into())).body(body).ok();
    }
    let (mut head, mut rest) = (vec![], body.into_data_stream());
    let end = loop {
        if let Some(i) = head.windows(8).position(|w| w == [0; 8]) {
            break i;
        }
        head.extend_from_slice(&rest.next().await?.ok()?);
        if head.len() > 1 << 20 {
            return None;
        }
    };
    let mut about: Value = serde_json::from_slice(&head[..end]).ok()?;
    about["statusCode"] = json!(about["statusCode"].as_u64().unwrap_or(200));
    let first = bytes::Bytes::copy_from_slice(&head[end + 8..]);
    let mut r = response(about.to_string().as_bytes(), false)?;
    *r.body_mut() = Body::from_stream(futures_util::stream::once(async { Ok(first) }).chain(rest));
    Some(r)
}

/// An entry of a CORS setting. Function URLs and API Gateway only differ in the first letter.
fn list<'a>(c: &'a Value, name: &str) -> Vec<&'a str> {
    let other = format!("{}{}", name[..1].to_lowercase(), &name[1..]);
    c[name].as_array().or(c[&other].as_array()).into_iter().flatten().filter_map(Value::as_str).collect()
}

fn allowed_origin(c: &Value, headers: &HeaderMap) -> Option<HeaderValue> {
    let origin = headers.get("origin")?;
    let text = origin.to_str().ok()?;
    let all = list(c, "AllowOrigins");
    if all.contains(&"*") {
        return Some(HeaderValue::from_static("*"));
    }
    all.iter().any(|o| *o == text || o.split_once('*').is_some_and(|(a, b)| text.len() >= a.len() + b.len() && text.starts_with(a) && text.ends_with(b))).then(|| origin.clone())
}

/// Answers a browser's question about whether it may send a request.
pub fn preflight(c: &Value, method: &Method, headers: &HeaderMap) -> Option<Response<Body>> {
    if c.is_null() || method != Method::OPTIONS || !headers.contains_key("access-control-request-method") {
        return None;
    }
    let mut r = Response::builder().status(204).body(Body::empty()).unwrap();
    if let Some(o) = allowed_origin(c, headers) {
        let h = r.headers_mut();
        h.insert("access-control-allow-origin", o);
        for (header, name) in [("access-control-allow-methods", "AllowMethods"), ("access-control-allow-headers", "AllowHeaders")] {
            if let Ok(v) = list(c, name).join(",").parse::<HeaderValue>() && !v.is_empty() {
                h.insert(header, v);
            }
        }
        if let Some(n) = c["MaxAge"].as_i64().or(c["maxAge"].as_i64()) {
            h.insert("access-control-max-age", n.into());
        }
        if c["AllowCredentials"] == true || c["allowCredentials"] == true {
            h.insert("access-control-allow-credentials", HeaderValue::from_static("true"));
        }
    }
    Some(r)
}

/// Adds the CORS headers to an answer. They replace any the function set itself.
pub fn add_cors(c: &Value, asked: &HeaderMap, h: &mut HeaderMap) {
    if c.is_null() {
        return;
    }
    if let Some(o) = allowed_origin(c, asked) {
        h.insert("access-control-allow-origin", o);
        if let Ok(v) = list(c, "ExposeHeaders").join(",").parse::<HeaderValue>() && !v.is_empty() {
            h.insert("access-control-expose-headers", v);
        }
        if c["AllowCredentials"] == true || c["allowCredentials"] == true {
            h.insert("access-control-allow-credentials", HeaderValue::from_static("true"));
        }
    }
}
