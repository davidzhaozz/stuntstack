//! Serving HTTP APIs.
use super::{Api, Call, auth::{Verdict, function_of}, members};
use crate::{httpevent::{self, problem}, lambda::Options, util::{now_ms, reach, url_decode, url_encode}, xray::{Trace, new_id}};
use axum::{body::Body, http::{HeaderMap, HeaderName, HeaderValue, Response}};
use serde_json::{Map, Value, json};
use std::time::Duration;

/// Values of `{name}` and `{name+}` when a path fits a route, and how exact the fit is.
pub fn fit(route: &str, path: &str) -> Option<(Map<String, Value>, Vec<u8>)> {
    let mut out = Map::new();
    let mut score = vec![];
    let trimmed = path.trim_matches('/');
    let mut p = trimmed.split('/').filter(|_| !trimmed.is_empty());
    for r in route.trim_matches('/').split('/').filter(|s| !s.is_empty()) {
        if let Some(name) = r.strip_prefix('{').and_then(|r| r.strip_suffix("+}")) {
            let rest: Vec<&str> = p.by_ref().collect();
            if rest.is_empty() {
                return None;
            }
            out.insert(name.into(), json!(url_decode(&rest.join("/")).unwrap_or_default()));
            score.push(1);
            return Some((out, score));
        }
        let s = p.next()?;
        if let Some(name) = r.strip_prefix('{').and_then(|r| r.strip_suffix('}')) {
            out.insert(name.into(), json!(url_decode(s).unwrap_or_default()));
            score.push(2);
        } else if r == s || Some(r) == url_decode(s).as_deref() {
            score.push(3);
        } else {
            return None;
        }
    }
    p.next().is_none().then_some((out, score))
}

/// Looks up `$request.header.x`, `$request.body.a.b`, `$context.y` and the like.
pub fn find(e: &str, c: &Call, path: &Value, context: &Value) -> Option<Value> {
    let e = e.strip_prefix('$')?;
    if let Some(k) = e.strip_prefix("request.header.") {
        let all: Vec<&str> = c.headers.get_all(k.to_lowercase()).iter().filter_map(|v| v.to_str().ok()).collect();
        return (!all.is_empty()).then(|| json!(all.join(",")));
    }
    if let Some(k) = e.strip_prefix("request.querystring.") {
        let all = c.queries();
        return Some(json!(all.get(k)?.as_array()?.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")));
    }
    if let Some(k) = e.strip_prefix("request.path.") {
        return path.get(k).cloned();
    }
    if let Some(k) = e.strip_prefix("request.body") {
        let text = String::from_utf8_lossy(&c.body).into_owned();
        if k.is_empty() {
            return Some(json!(text));
        }
        let v: Value = serde_json::from_str(&text).ok()?;
        return crate::jsonpath::Path::parse(&format!("${k}"))?.get(&v);
    }
    match e {
        "request.path" => return Some(json!(c.path)),
        "request.method" => return Some(json!(c.method)),
        _ => {}
    }
    let k = e.strip_prefix("context.").map(|k| (context, k)).or(e.strip_prefix("stageVariables.").map(|k| (&context["stageVariables"], k)))?;
    k.1.split('.').try_fold(k.0, |v, k| v.get(k)).cloned()
}

fn text(v: Value) -> String {
    match v { Value::String(s) => s, v => v.to_string() }
}

/// Fills in a parameter: an expression, or text with `${...}` parts.
fn fill(t: &str, get: &dyn Fn(&str) -> Option<Value>) -> Option<Value> {
    if t.starts_with('$') && !t.starts_with("${") {
        return get(t);
    }
    let (mut out, mut rest) = (String::new(), t);
    while let Some((a, b)) = rest.split_once("${") {
        let (e, after) = b.split_once('}')?;
        out += a;
        out += &get(&format!("${e}")).map(text).unwrap_or_default();
        rest = after;
    }
    Some(json!(out + rest))
}

/// Replaces `${stageVariables.name}` in an address.
pub fn stage_fill(t: &str, variables: &Value) -> String {
    fill(t, &|e| variables.get(e.strip_prefix("$stageVariables.")?).cloned()).map_or(t.into(), text)
}

const HOP: &[&str] = &["connection", "keep-alive", "transfer-encoding", "te", "trailer", "upgrade", "host", "content-length", "expect", "proxy-connection"];

impl Api {
    /// Sends a request on to another web server and returns its answer.
    pub(super) async fn forward(&self, method: &str, url: &str, headers: HeaderMap, body: bytes::Bytes, limit: Duration) -> Result<Response<Body>, (u16, String)> {
        let url = reach(url, self.in_container).map_err(|e| (500, e))?;
        let mut r = self.http.request(method.parse().unwrap_or_default(), url).timeout(limit).body(body);
        for (k, v) in headers.iter().filter(|(k, _)| !HOP.contains(&k.as_str())) {
            r = r.header(k, v);
        }
        let r = r.send().await.map_err(|e| if e.is_timeout() { (504, "it took too long".to_string()) } else { (502, format!("it could not be reached: {e}")) })?;
        let mut out = Response::builder().status(r.status());
        for (k, v) in r.headers().iter().filter(|(k, _)| !HOP.contains(&k.as_str())) {
            out = out.header(k, v);
        }
        let b = r.bytes().await.map_err(|e| (502, e.to_string()))?;
        Ok(out.body(Body::from(b)).unwrap())
    }

    pub(super) fn trace(&self, a: &Value, stage: &str, c: &Call, t: &Trace, id: &str, began: i64, status: u16) {
        if !t.sampled {
            return;
        }
        let mut s = json!({"trace_id": t.root, "id": id, "name": format!("{}/{stage}", a["about"]["name"].as_str().unwrap_or("")), "origin": "AWS::ApiGateway::Stage", "start_time": began as f64 / 1000.0, "end_time": now_ms() as f64 / 1000.0,
            "http": {"request": {"url": format!("http://{}{}", c.domain, c.path), "method": c.method, "client_ip": "127.0.0.1", "user_agent": c.header("user-agent")}, "response": {"status": status}}, "aws": {"api_gateway": {"rest_api_id": a["id"], "stage": stage, "request_id": c.id}}});
        if let Some(p) = &t.parent {
            s["parent_id"] = json!(p);
        }
        match status { 429 => (s["throttle"], s["error"]) = (json!(true), json!(true)), 400..=499 => s["error"] = json!(true), 500.. => s["fault"] = json!(true), _ => {} }
        self.xray.put(s);
    }

    pub(super) async fn http_api(&self, a: &Value, c: &Call) -> Response<Body> {
        let stage = &a["stages"][&c.stage];
        let cors = &a["about"]["corsConfiguration"];
        if stage.is_null() || a["about"]["disableExecuteApiEndpoint"] == true {
            return problem(404, "Not Found");
        }
        if let Some(r) = httpevent::preflight(cors, &c.method.parse().unwrap_or_default(), &c.headers) {
            return r;
        }
        let mut r = self.http_route(a, stage, c).await;
        httpevent::add_cors(cors, &c.headers, r.headers_mut());
        r.headers_mut().insert("apigw-requestid", HeaderValue::from_str(&c.id).unwrap());
        r
    }

    async fn http_route(&self, a: &Value, stage: &Value, c: &Call) -> Response<Body> {
        let now = Self::frozen(a, stage);
        // The most exact path wins, then a named method over ANY, and $default comes last.
        let best = members(&now["routes"]).filter_map(|(_, r)| {
            let key = r["routeKey"].as_str()?;
            if key == "$default" {
                return Some((vec![], 0, r, Map::new()));
            }
            let (m, p) = key.split_once(' ')?;
            let (params, score) = fit(p, &c.path)?;
            (m == "ANY" || m == c.method).then(|| ([vec![9], score].concat(), u8::from(m != "ANY"), r, params))
        }).max_by(|x, y| (&x.0, x.1).cmp(&(&y.0, y.1)));
        let Some((_, _, route, params)) = best else { return problem(404, "Not Found") };
        let (key, params) = (route["routeKey"].as_str().unwrap_or(""), Value::Object(params));
        let variables = &stage["stageVariables"];
        let base = httpevent::version_two(&httpevent::Request { method: &c.method, path: &(if c.stage == "$default" { c.path.clone() } else { format!("/{}{}", c.stage, c.path) }), query: &c.query, headers: &c.headers, body: &c.body, route: key, stage: &c.stage, api: a["id"].as_str().unwrap_or(""), domain: &c.domain, request_id: &c.id });
        let mut context = base["requestContext"].clone();
        context["accountId"] = a["account"].clone();
        context["stageVariables"] = variables.clone();
        let arn = format!("arn:aws:execute-api:{}:{}:{}/{}/{}{}", a["region"].as_str().unwrap_or(""), a["account"].as_str().unwrap_or(""), a["id"].as_str().unwrap_or(""), c.stage, c.method, c.path);
        let one = |event: &mut Value| {
            for (k, v) in [("pathParameters", &params), ("stageVariables", variables)] {
                if v.as_object().is_some_and(|o| !o.is_empty()) {
                    event[k] = v.clone();
                }
            }
        };
        let who = &now["authorizers"][route["authorizerId"].as_str().unwrap_or("")];
        let verdict = match route["authorizationType"].as_str().unwrap_or("NONE") {
            "JWT" => self.jwt(who, &route["authorizationScopes"], c).await,
            "AWS_IAM" if !c.headers.contains_key("authorization") => Verdict::Forbidden,
            "CUSTOM" => {
                let sources: Vec<&str> = who["identitySource"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                let found: Vec<_> = sources.iter().filter_map(|s| find(s, c, &params, &context)).collect();
                if found.len() < sources.len() {
                    Verdict::Unauthorized
                } else {
                    let two = who["authorizerPayloadFormatVersion"] != "1.0";
                    let mut e = if two { base.clone() } else { httpevent::version_one(c.into_one(a, key.split(' ').next_back().unwrap_or(""), &params, variables, &Value::Null)) };
                    e.as_object_mut().unwrap().shift_remove("body");
                    e.as_object_mut().unwrap().shift_remove("isBase64Encoded");
                    e["type"] = json!("REQUEST");
                    e[if two { "routeArn" } else { "methodArn" }] = json!(arn);
                    e["identitySource"] = if two { json!(found) } else { json!(found.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")) };
                    one(&mut e);
                    match self.ask(who["authorizerUri"].as_str().unwrap_or(""), e, &arn, two && who["enableSimpleResponses"] == true).await {
                        Verdict::Yes(v) if two && who["enableSimpleResponses"] != true => Verdict::Yes(json!({"lambda": v})),
                        v => v,
                    }
                }
            }
            _ => Verdict::Yes(Value::Null),
        };
        let caller = match verdict {
            Verdict::Yes(v) => v,
            Verdict::Unauthorized => return problem(401, "Unauthorized"),
            Verdict::Forbidden => return problem(403, "Forbidden"),
            Verdict::Broken(e) => {
                println!("api {}: {e}", c.id);
                return problem(500, "Internal Server Error");
            }
        };
        context["authorizer"] = if caller["lambda"].is_object() { caller["lambda"].clone() } else if caller["jwt"].is_object() { json!({"claims": caller["jwt"]["claims"], "jwt": caller["jwt"]}) } else { caller.clone() };

        let i = &now["integrations"][route["target"].as_str().unwrap_or("").trim_start_matches("integrations/")];
        if i.is_null() {
            return problem(500, "Internal Server Error");
        }
        let limit = Duration::from_millis(i["timeoutInMillis"].as_u64().unwrap_or(30000));
        let failed = |e: String| {
            println!("api {}: the integration failed: {e}", c.id);
            problem(500, "Internal Server Error")
        };
        let get = |e: &str| find(e, c, &params, &context);
        let mut r = if let Some(sub) = i["integrationSubtype"].as_str() {
            let (service, op) = sub.split_once('-').unwrap_or((sub, ""));
            let mut input: Map<String, Value> = members(&i["requestParameters"]).filter_map(|(k, v)| Some((k.clone(), fill(v.as_str()?, &get)?))).collect();
            let region = input.shift_remove("Region").and_then(|r| r.as_str().map(String::from)).unwrap_or(a["region"].as_str().unwrap_or("").into());
            let (service, input) = match service {
                "SQS" => {
                    for k in ["DelaySeconds", "MaxNumberOfMessages", "VisibilityTimeout", "WaitTimeSeconds"] {
                        if let Some(n) = input.get(k).and_then(|v| v.as_str()?.parse::<i64>().ok()) {
                            input[k] = json!(n);
                        }
                    }
                    if let Some(v) = input.get("MessageAttributes").and_then(|v| serde_json::from_str(v.as_str()?).ok()) {
                        input["MessageAttributes"] = v;
                    }
                    ("sqs", Value::Object(input))
                }
                "EventBridge" => {
                    if let Some(d) = input.get("Detail").filter(|d| !d.is_string()).map(Value::to_string) {
                        input["Detail"] = json!(d);
                    }
                    ("events", json!({"Entries": [input]}))
                }
                _ => {
                    for (new, old) in [("stateMachineArn", "StateMachineArn"), ("executionArn", "ExecutionArn"), ("input", "Input"), ("name", "Name"), ("cause", "Cause"), ("error", "Error"), ("region", "")] {
                        if let Some(v) = input.shift_remove(old) {
                            input.insert(new.into(), json!(text(v)));
                        }
                    }
                    ("states", Value::Object(input))
                }
            };
            match self.own.json(service, op, &region, a["account"].as_str().unwrap_or(""), &input).await {
                Ok(v) => Response::builder().header("content-type", "application/json").body(Body::from(v.to_string())).unwrap(),
                Err((code, m)) => Response::builder().status(400).header("content-type", "application/json").body(Body::from(json!({"__type": code, "message": m}).to_string())).unwrap(),
            }
        } else if i["integrationType"] == "HTTP_PROXY" {
            let mut url = stage_fill(i["integrationUri"].as_str().unwrap_or(""), variables);
            for (k, v) in members(&params) {
                let v = url_encode(v.as_str().unwrap_or(""));
                url = url.replace(&format!("{{{k}}}"), &v).replace(&format!("{{{k}+}}"), &v);
            }
            let mut headers = c.headers.clone();
            headers.insert("via", HeaderValue::from_static("HTTP/1.1 AmazonAPIGateway"));
            let mut query: Vec<(String, String)> = crate::util::parse_form(&c.query).unwrap_or_default();
            for (k, v) in members(&i["requestParameters"]) {
                let Some((how, what)) = k.split_once(':') else { continue };
                let v = fill(v.as_str().unwrap_or(""), &get).map(text);
                let name = what.split_once('.').map_or("", |w| w.1);
                if what.starts_with("header.") && let Ok(n) = name.parse::<HeaderName>() {
                    if how != "append" { headers.remove(&n); }
                    if let Some(v) = v.and_then(|v| v.parse::<HeaderValue>().ok()).filter(|_| how != "remove") { headers.append(n, v); }
                } else if what.starts_with("querystring.") {
                    if how != "append" { query.retain(|q| q.0 != name); }
                    if let Some(v) = v.filter(|_| how != "remove") { query.push((name.into(), v)); }
                } else if what == "path" && let Some(v) = v && let Ok(mut u) = url.parse::<reqwest::Url>() {
                    u.set_path(&v);
                    url = u.to_string();
                }
            }
            if !query.is_empty() {
                url += if url.contains('?') { "&" } else { "?" };
                url += &query.iter().map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v))).collect::<Vec<_>>().join("&");
            }
            let method = i["integrationMethod"].as_str().filter(|m| *m != "ANY").unwrap_or(&c.method);
            match self.forward(method, &url, headers, c.body.clone(), limit).await {
                Ok(r) => r,
                Err((504, _)) => return problem(504, "Gateway Timeout"),
                Err((_, e)) => { println!("api {}: {url}: {e}", c.id); return problem(503, "Service Unavailable") }
            }
        } else {
            let uri = stage_fill(i["integrationUri"].as_str().unwrap_or(""), variables);
            let Some(f) = function_of(&uri) else { return failed(format!("{uri} is not a function")) };
            let two = i["payloadFormatVersion"] == "2.0";
            let mut e = if two { base } else { httpevent::version_one(c.into_one(a, key.split(' ').next_back().unwrap_or(""), &params, variables, &context["authorizer"])) };
            if two {
                e["requestContext"]["accountId"] = a["account"].clone();
                if !caller.is_null() {
                    e["requestContext"]["authorizer"] = caller;
                }
                one(&mut e);
            }
            let t = Trace::read(c.header("x-amzn-trace-id"), false);
            let o = Options { trace: Some(t.header(t.parent.as_deref().unwrap_or(&new_id()))), ..Default::default() };
            let done = match tokio::time::timeout(limit, self.lambda.invoke(f, e.to_string().into(), o)).await {
                Err(_) => return problem(503, "Service Unavailable"),
                Ok(Err(e)) => return failed(e.message),
                Ok(Ok(d)) => d,
            };
            let bad = done.error.is_some();
            let b = done.bytes().await;
            if bad {
                return failed(String::from_utf8_lossy(&b).into());
            }
            match httpevent::response(&b, two) { Some(r) => r, None => return failed("the function's answer has no statusCode".into()) }
        };
        // Changes to the answer, by status code.
        let status = r.status().as_str().to_string();
        for (k, v) in members(&i["responseParameters"][&status]) {
            let v = v.as_str().unwrap_or("");
            if k == "overwrite:statuscode" {
                if let Ok(s) = v.parse() { *r.status_mut() = s; }
                continue;
            }
            let Some((how, name)) = k.split_once(":header.") else { continue };
            let Ok(name) = name.parse::<HeaderName>() else { continue };
            let value = fill(v, &|e| match e.strip_prefix("$response.header.") { Some(h) => r.headers().get(h).and_then(|v| v.to_str().ok()).map(|v| json!(v)), None => get(e) }).map(text).and_then(|v| v.parse::<HeaderValue>().ok());
            if how != "append" { r.headers_mut().remove(&name); }
            if let Some(v) = value.filter(|_| how != "remove") { r.headers_mut().append(name, v); }
        }
        r
    }
}

impl Call {
    pub(super) fn into_one<'a>(&'a self, a: &'a Value, resource: &'a str, params: &'a Value, variables: &'a Value, authorizer: &'a Value) -> httpevent::One<'a> {
        httpevent::One { method: &self.method, resource, path: &self.path, query: self.queries(), headers: &self.headers, body: &self.body, params, variables, authorizer, stage: &self.stage, api: a["id"].as_str().unwrap_or(""), account: a["account"].as_str().unwrap_or(""), domain: &self.domain, request_id: &self.id, rest: a["type"] == "REST" }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn routes() {
        let f = |r: &str, p: &str| fit(r, p).map(|x| Value::Object(x.0).to_string());
        assert_eq!(f("/a/{id}", "/a/x%20y").as_deref(), Some(r#"{"id":"x y"}"#));
        assert_eq!(f("/a/{p+}", "/a/b/c").as_deref(), Some(r#"{"p":"b/c"}"#));
        assert_eq!(f("/", "/").as_deref(), Some("{}"));
        assert!(f("/a", "/a/b").is_none() && f("/{p+}", "/").is_none() && f("/a/b", "/a").is_none() && f("/", "/x").is_none());
        assert!(fit("/a/{x}", "/a/b").unwrap().1 > fit("/{p+}", "/a/b").unwrap().1);
    }
}
