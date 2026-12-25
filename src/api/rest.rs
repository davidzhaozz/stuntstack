//! Serving REST APIs: methods, mapping templates, validators, keys and custom errors.
use super::{Api, Call, auth::{Verdict, function_of}, http::{fit, stage_fill}, members, schema, vtl::Vtl};
use crate::{httpevent, jsonpath::Path, lambda::Options, util::{now_ms, parse_form, url_encode}, xray::{Trace, new_id}};
use axum::{body::Body, http::{HeaderMap, HeaderName, HeaderValue, Response}};
use base64::{Engine, prelude::BASE64_STANDARD as B64};
use serde_json::{Map, Value, json};
use std::time::Duration;

/// An error API Gateway answers itself: its type, status and message.
struct Oops(&'static str, u16, String);
fn oops<T>(kind: &'static str, status: u16, m: impl Into<String>) -> Result<T, Oops> {
    Err(Oops(kind, status, m.into()))
}

/// What came back from an integration.
struct Back {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
    /// What selection patterns are compared with.
    pattern: String,
}

fn text(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), String::from)
}

impl Api {
    pub(super) async fn rest(&self, a: &Value, c: &Call) -> Response<Body> {
        let began = now_ms();
        let stage = &a["stages"][&c.stage];
        let t = Trace::read(c.header("x-amzn-trace-id"), stage["tracingEnabled"] == true);
        let id = new_id();
        let now = if stage.is_null() { Value::Null } else { Self::frozen(a, stage) };
        let mut context = json!({});
        let r = match self.rest_route(a, stage, &now, c, &t.header(&id), &mut context).await {
            Ok(r) => r,
            Err(Oops(kind, status, m)) => {
                println!("api {}: {status} {kind}: {m}", c.id);
                // Details of what went wrong inside only go to the log, as on AWS.
                let shown = match kind { "API_CONFIGURATION_ERROR" | "AUTHORIZER_CONFIGURATION_ERROR" | "INTEGRATION_FAILURE" | "DEFAULT_5XX" => "Internal server error".to_string(), _ => m.clone() };
                context["error"] = json!({"message": shown, "messageString": json!(shown).to_string(), "responseType": kind, "validationErrorString": m});
                let g = [kind, if status < 500 { "DEFAULT_4XX" } else { "DEFAULT_5XX" }].iter().map(|k| &now["gatewayresponses"][*k]).find(|g| !g.is_null()).unwrap_or(&Value::Null);
                let status = g["statusCode"].as_str().and_then(|s| s.parse().ok()).unwrap_or(status);
                let body = match g["responseTemplates"]["application/json"].as_str() {
                    Some(t) => Vtl::new(String::from_utf8_lossy(&c.body).into(), json!({"header": {}, "querystring": {}, "path": {}}), context.clone(), stage["variables"].clone()).render(t).unwrap_or_default(),
                    None => json!({"message": shown}).to_string(),
                };
                let mut r = Response::builder().status(status).header("content-type", "application/json").header("x-amzn-errortype", match status { 403 => "ForbiddenException", 401 => "UnauthorizedException", 400 => "BadRequestException", _ => "InternalServerErrorException" }).body(Body::from(body)).unwrap();
                for (k, v) in members(&g["responseParameters"]) {
                    let v = v.as_str().unwrap_or("");
                    let value = if v.starts_with('\'') { v.trim_matches('\'').to_string() } else { v.strip_prefix("method.request.header.").and_then(|h| c.header(&h.to_lowercase())).unwrap_or("").into() };
                    if let (Ok(k), Ok(v)) = (k.trim_start_matches("gatewayresponse.header.").parse::<HeaderName>(), value.parse()) {
                        r.headers_mut().insert(k, v);
                    }
                }
                r
            }
        };
        let mut r = r;
        r.headers_mut().insert("x-amzn-requestid", HeaderValue::from_str(&c.id).unwrap());
        if t.sampled {
            r.headers_mut().insert("x-amzn-trace-id", HeaderValue::from_str(&format!("Root={}", t.root)).unwrap());
        }
        self.trace(a, &c.stage, c, &t, &id, began, r.status().as_u16());
        r
    }

    async fn rest_route(&self, a: &Value, stage: &Value, now: &Value, c: &Call, trace: &str, context: &mut Value) -> Result<Response<Body>, Oops> {
        if now.is_null() || a["about"]["disableExecuteApiEndpoint"] == true {
            return oops("DEFAULT_4XX", 403, "Forbidden");
        }
        let best = members(&now["resources"]).filter_map(|(_, r)| {
            let (params, score) = fit(r["path"].as_str()?, &c.path)?;
            let ms = &r["resourceMethods"];
            let m = [&c.method, "ANY"].into_iter().map(|m| &ms[m]).find(|m| !m.is_null());
            Some((score, r, m, params))
        }).max_by(|x, y| x.0.cmp(&y.0));
        let Some((_, resource, Some(method), params)) = best else { return oops("MISSING_AUTHENTICATION_TOKEN", 403, "Missing Authentication Token") };
        let (path, params, variables) = (resource["path"].as_str().unwrap_or(""), Value::Object(params), &stage["variables"]);
        let mut event = httpevent::version_one(c.into_one(a, path, &params, variables, &Value::Null));
        event["requestContext"]["resourceId"] = resource["id"].clone();
        event["requestContext"]["identity"]["apiKey"] = c.header("x-api-key").map_or(Value::Null, |k| json!(k));
        // REST APIs hand bodies over as text unless their type is listed as binary.
        let binary = |kind: &str| a["about"]["binaryMediaTypes"].as_array().is_some_and(|b| b.iter().filter_map(Value::as_str).any(|b| b == "*/*" || kind.split(';').next().unwrap_or("").trim() == b || b.strip_suffix("/*").is_some_and(|b| kind.starts_with(b))));
        if !c.body.is_empty() {
            let bin = binary(c.header("content-type").unwrap_or("application/json"));
            (event["body"], event["isBase64Encoded"]) = if bin { (json!(B64.encode(&c.body)), json!(true)) } else { (json!(String::from_utf8_lossy(&c.body)), json!(false)) };
        }
        *context = event["requestContext"].clone();
        let arn = format!("arn:aws:execute-api:{}:{}:{}/{}/{}{}", a["region"].as_str().unwrap_or(""), a["account"].as_str().unwrap_or(""), a["id"].as_str().unwrap_or(""), c.stage, c.method, c.path);

        // ---- who is calling ----
        match method["authorizationType"].as_str().unwrap_or("NONE") {
            "AWS_IAM" if !c.headers.contains_key("authorization") => return oops("MISSING_AUTHENTICATION_TOKEN", 403, "Missing Authentication Token"),
            "CUSTOM" => {
                let who = &now["authorizers"][method["authorizerId"].as_str().unwrap_or("")];
                if who.is_null() {
                    return oops("AUTHORIZER_CONFIGURATION_ERROR", 500, "the method's authorizer does not exist");
                }
                let sources = who["identitySource"].as_str().unwrap_or(if who["type"] == "TOKEN" { "method.request.header.Authorization" } else { "" });
                let found: Vec<_> = sources.split(',').map(str::trim).filter(|s| !s.is_empty()).map(|s| value(s, c, &params, context, variables)).collect();
                if found.iter().any(|f| f.as_ref().is_none_or(|f| f == "")) {
                    return oops("UNAUTHORIZED", 401, "Unauthorized");
                }
                let e = if who["type"] == "TOKEN" {
                    let token = found.into_iter().next().flatten().unwrap_or_default();
                    if who["identityValidationExpression"].as_str().and_then(|r| regex_lite::Regex::new(r).ok()).is_some_and(|r| !r.is_match(token.as_str().unwrap_or(""))) {
                        return oops("UNAUTHORIZED", 401, "Unauthorized");
                    }
                    json!({"type": "TOKEN", "methodArn": arn, "authorizationToken": token})
                } else {
                    let mut e = event.clone();
                    let o = e.as_object_mut().unwrap();
                    o.shift_remove("body");
                    o.shift_remove("isBase64Encoded");
                    (e["type"], e["methodArn"]) = (json!("REQUEST"), json!(arn));
                    e
                };
                match self.ask(&stage_fill(who["authorizerUri"].as_str().unwrap_or(""), variables), e, &arn, false).await {
                    Verdict::Yes(v) => {
                        event["requestContext"]["authorizer"] = v.clone();
                        context["authorizer"] = v;
                    }
                    Verdict::Unauthorized => return oops("UNAUTHORIZED", 401, "Unauthorized"),
                    Verdict::Forbidden => return oops("ACCESS_DENIED", 403, "User is not authorized to access this resource with an explicit deny"),
                    Verdict::Broken(e) => return oops("AUTHORIZER_CONFIGURATION_ERROR", 500, e),
                }
            }
            _ => {}
        }
        if method["apiKeyRequired"] == true {
            let key = if a["about"]["apiKeySource"] == "AUTHORIZER" { context["authorizer"]["usageIdentifierKey"].as_str() } else { c.header("x-api-key") };
            let known = key.and_then(|k| self.kv.list(super::KEY).ok()?.into_iter().find(|x| x["value"] == k && x["enabled"] == true));
            let plan = known.as_ref().is_some_and(|k| self.kv.list(super::PLAN).unwrap_or_default().iter().any(|p| {
                p["Keys"].as_array().is_some_and(|a| a.contains(&k["id"])) && p["apiStages"].as_array().is_some_and(|s| s.iter().any(|s| s["apiId"] == a["id"] && s["stage"] == c.stage.as_str()))
            }));
            if !plan {
                return oops("INVALID_API_KEY", 403, "Forbidden");
            }
            event["requestContext"]["identity"]["apiKeyId"] = known.unwrap()["id"].clone();
        }

        // ---- is the request in order ----
        let v = &now["requestvalidators"][method["requestValidatorId"].as_str().unwrap_or("")];
        let kind = c.header("content-type").unwrap_or("application/json").split(';').next().unwrap_or("").trim().to_string();
        if v["validateRequestParameters"] == true {
            let lost: Vec<_> = members(&method["requestParameters"]).filter(|(k, need)| **need == true && value(k, c, &params, context, variables).is_none_or(|v| v == "")).map(|(k, _)| k.rsplit('.').next().unwrap_or("").to_string()).collect();
            if !lost.is_empty() {
                return oops("BAD_REQUEST_PARAMETERS", 400, format!("Missing required request parameters: [{}]", lost.join(", ")));
            }
        }
        if v["validateRequestBody"] == true && let Some(m) = method["requestModels"][&kind].as_str() {
            let model = |m: &str| now["models"][m]["schema"].as_str().and_then(|s| serde_json::from_str(s).ok());
            let Some(s) = model(m) else { return oops("API_CONFIGURATION_ERROR", 500, format!("the model {m} does not exist")) };
            let wrong = match serde_json::from_slice(&c.body) { Ok(b) => schema::check(&s, &b, &model, 0), Err(_) => vec!["the body is not JSON".into()] };
            if !wrong.is_empty() {
                println!("api {}: {}", c.id, wrong.join(", "));
                context["validationErrors"] = json!(wrong);
                return oops("BAD_REQUEST_BODY", 400, "Invalid request body");
            }
        }

        // ---- the integration ----
        let i = &method["methodIntegration"];
        let limit = Duration::from_millis(i["timeoutInMillis"].as_u64().unwrap_or(29000));
        let uri = stage_fill(i["uri"].as_str().unwrap_or(""), variables);
        if i["type"] == "AWS_PROXY" {
            let Some(f) = function_of(&uri) else { return oops("API_CONFIGURATION_ERROR", 500, format!("{uri} is not a function")) };
            let done = match tokio::time::timeout(limit, self.lambda.invoke(f, event.to_string().into(), Options { trace: Some(trace.into()), ..Default::default() })).await {
                Err(_) => return oops("INTEGRATION_TIMEOUT", 504, "Endpoint request timed out"),
                Ok(Err(e)) => return oops("API_CONFIGURATION_ERROR", 500, e.message),
                Ok(Ok(d)) => d,
            };
            let failed = done.error.is_some();
            let b = done.bytes().await;
            if failed {
                return oops("INTEGRATION_FAILURE", 502, String::from_utf8_lossy(&b));
            }
            let mut v: Value = serde_json::from_slice(&b).unwrap_or_default();
            // The body stays base64 unless its type is listed as binary.
            if v["isBase64Encoded"] == true && !binary(c.header("accept").unwrap_or("*/*").split(',').next().unwrap_or("")) {
                v["isBase64Encoded"] = json!(false);
            }
            let proxy = v.is_object() && v.as_object().unwrap().keys().all(|k| ["statusCode", "headers", "multiValueHeaders", "body", "isBase64Encoded"].contains(&k.as_str())) && (v["body"].is_null() || v["body"].is_string());
            return match httpevent::response(v.to_string().as_bytes(), false).filter(|_| proxy) {
                Some(r) => Ok(r),
                None => oops("INTEGRATION_FAILURE", 502, format!("Malformed Lambda proxy response: {}", v.to_string().chars().take(300).collect::<String>())),
            };
        }

        let query: Map<_, _> = c.queries().into_iter().filter_map(|(k, v)| Some((k, v.as_array()?.last()?.clone()))).collect();
        let headers: Map<_, _> = members(&event["headers"]).map(|(k, v)| (k.clone(), v.clone())).collect();
        let mut vtl = Vtl::new(String::from_utf8_lossy(&c.body).into(), json!({"path": params, "querystring": query, "header": headers}), context.clone(), variables.clone());
        let templates = &i["requestTemplates"];
        let none = members(templates).next().is_none();
        let body = match templates[&kind].as_str() {
            Some(t) => vtl.render(t).map_err(|e| Oops("API_CONFIGURATION_ERROR", 500, format!("the request template failed: {e}")))?.into_bytes(),
            None if !none && i["passthroughBehavior"] == "WHEN_NO_TEMPLATES" || i["passthroughBehavior"] == "NEVER" => return oops("UNSUPPORTED_MEDIA_TYPE", 415, "Unsupported Media Type"),
            None => c.body.to_vec(),
        };
        // Parameters that go to particular places in the integration's request.
        let mut sent = HeaderMap::new();
        let (mut more, mut url) = (vec![], uri.clone());
        for (k, v) in members(&i["requestParameters"]) {
            let Some(v) = value(v.as_str().unwrap_or(""), c, &params, context, variables).map(|v| text(&v)) else { continue };
            let Some((place, name)) = k.strip_prefix("integration.request.").and_then(|k| k.split_once('.')) else { continue };
            match place {
                "header" => if let (Ok(n), Ok(v)) = (name.parse::<HeaderName>(), v.parse()) { sent.insert(n, v); },
                "path" => url = url.replace(&format!("{{{name}}}"), &url_encode(&v)),
                _ => more.push(format!("{}={}", url_encode(name), url_encode(&v))),
            }
        }
        if i["type"] == "HTTP_PROXY" {
            for (k, v) in members(&params) {
                let v = url_encode(v.as_str().unwrap_or(""));
                url = url.replace(&format!("{{{k}}}"), &v).replace(&format!("{{{k}+}}"), &v);
            }
            for (k, v) in &c.headers {
                if !sent.contains_key(k) { sent.append(k.clone(), v.clone()); }
            }
            more.extend((!c.query.is_empty()).then(|| c.query.clone()));
        }
        if !more.is_empty() {
            url = format!("{url}{}{}", if url.contains('?') { "&" } else { "?" }, more.join("&"));
        }
        let verb = i["httpMethod"].as_str().filter(|m| *m != "ANY").unwrap_or(&c.method);
        let unpack = async |r: Response<Body>| -> Back {
            let (h, b) = r.into_parts();
            let b = axum::body::to_bytes(b, usize::MAX).await.unwrap_or_default();
            Back { status: h.status.as_u16(), headers: h.headers, body: b.to_vec(), pattern: h.status.as_str().into() }
        };
        let back = match i["type"].as_str().unwrap_or("") {
            "MOCK" => {
                let v: Value = serde_json::from_slice(&body).unwrap_or_default();
                let Some(s) = v["statusCode"].as_u64().or(v["statusCode"].as_str().and_then(|s| s.parse().ok())) else { return oops("API_CONFIGURATION_ERROR", 500, "a MOCK integration's template has to make a statusCode") };
                Back { status: s as u16, headers: HeaderMap::new(), body: vec![], pattern: s.to_string() }
            }
            t @ ("HTTP" | "HTTP_PROXY") => {
                if t == "HTTP" && !sent.contains_key("content-type") {
                    sent.insert("content-type", HeaderValue::from_str(&kind).unwrap_or(HeaderValue::from_static("application/json")));
                }
                match self.forward(verb, &url, sent, body.into(), limit).await {
                    Ok(r) if t == "HTTP_PROXY" => return Ok(r),
                    Ok(r) => unpack(r).await,
                    Err((504, _)) => return oops("INTEGRATION_TIMEOUT", 504, "Endpoint request timed out"),
                    Err((_, e)) => return oops("INTEGRATION_FAILURE", 502, format!("{url}: {e}")),
                }
            }
            _ => match function_of(&uri) {
                Some(f) => {
                    if sent.get("x-amz-invocation-type").is_some_and(|t| t == "Event") {
                        self.lambda.later(f, body.into()).map_err(|e| Oops("API_CONFIGURATION_ERROR", 500, e.message))?;
                        Back { status: 202, headers: HeaderMap::new(), body: vec![], pattern: String::new() }
                    } else {
                        let done = match tokio::time::timeout(limit, self.lambda.invoke(f, body.into(), Options { trace: Some(trace.into()), ..Default::default() })).await {
                            Err(_) => return oops("INTEGRATION_TIMEOUT", 504, "Endpoint request timed out"),
                            Ok(Err(e)) => return oops("API_CONFIGURATION_ERROR", 500, e.message),
                            Ok(Ok(d)) => d,
                        };
                        let failed = done.error.is_some();
                        let b = done.bytes().await.to_vec();
                        // Patterns look at the error message; without an error only the default fits.
                        let pattern = if failed { serde_json::from_slice::<Value>(&b).ok().map(|v| text(&v["errorMessage"])).unwrap_or_default() } else { String::new() };
                        Back { status: 200, headers: HeaderMap::new(), body: b, pattern }
                    }
                }
                None => match tokio::time::timeout(limit, self.aws(a, &uri, verb, &sent, &more, body)).await {
                    Err(_) => return oops("INTEGRATION_TIMEOUT", 504, "Endpoint request timed out"),
                    Ok(Err(e)) => return oops("API_CONFIGURATION_ERROR", 500, e),
                    Ok(Ok(b)) => b,
                },
            },
        };

        // ---- the answer ----
        let all = &i["integrationResponses"];
        let fits = |p: &str| regex_lite::Regex::new(&format!("^(?s:{p})$")).is_ok_and(|r| r.is_match(&back.pattern));
        let chosen = members(all).find(|(_, r)| r["selectionPattern"].as_str().is_some_and(|p| !p.is_empty() && !back.pattern.is_empty() && fits(p)))
            .or_else(|| members(all).find(|(_, r)| r["selectionPattern"].as_str().is_none_or(str::is_empty)));
        let Some((code, chosen)) = chosen else { return oops("API_CONFIGURATION_ERROR", 500, format!("no integration response fits; add one for status {}", back.status)) };
        let mut r = Response::builder().status(code.parse::<u16>().unwrap_or(200));
        let mut set = HeaderMap::new();
        for (k, v) in members(&chosen["responseParameters"]) {
            let v = v.as_str().unwrap_or("");
            let found = if let Some(h) = v.strip_prefix("integration.response.header.") { back.headers.get(h.to_lowercase()).and_then(|h| h.to_str().ok()).map(String::from) }
                else if let Some(p) = v.strip_prefix("integration.response.body") { if p.is_empty() { Some(String::from_utf8_lossy(&back.body).into()) } else { serde_json::from_slice::<Value>(&back.body).ok().and_then(|b| Path::parse(&format!("${p}"))?.get(&b)).map(|v| text(&v)) } }
                else { value(v, c, &params, context, variables).map(|v| text(&v)) };
            if let (Ok(k), Some(Ok(v))) = (k.trim_start_matches("method.response.header.").parse::<HeaderName>(), found.map(|f| f.parse())) {
                set.insert(k, v);
            }
        }
        let t = &chosen["responseTemplates"];
        let accept = c.header("accept").unwrap_or("").split([',', ';']).next().unwrap_or("").to_string();
        let (kind, template) = t[&accept].as_str().map(|t| (accept.as_str(), t)).or(t["application/json"].as_str().map(|t| ("application/json", t))).or(members(t).next().and_then(|(k, t)| Some((k.as_str(), t.as_str()?)))).map_or(("application/json", None), |(k, t)| (k, Some(t)));
        let body = match template.filter(|t| !t.is_empty()) {
            Some(t) => {
                vtl.body = String::from_utf8_lossy(&back.body).into();
                let out = vtl.render(t).map_err(|e| Oops("API_CONFIGURATION_ERROR", 500, format!("the response template failed: {e}")))?;
                // Templates may change the status and headers.
                let o = &vtl.vars["context"]["responseOverride"];
                if let Some(s) = o["status"].as_u64() { r = r.status(s as u16); }
                for (k, v) in members(&o["header"]) {
                    if let (Ok(k), Ok(v)) = (k.parse::<HeaderName>(), text(v).parse()) { set.insert(k, v); }
                }
                out.into_bytes()
            }
            None => back.body,
        };
        if !set.contains_key("content-type") {
            r = r.header("content-type", kind);
        }
        let mut r = r.body(Body::from(body)).map_err(|e| Oops("API_CONFIGURATION_ERROR", 500, e.to_string()))?;
        r.headers_mut().extend(set);
        Ok(r)
    }

    /// An integration with another AWS service, answered by this emulator's own.
    async fn aws(&self, a: &Value, uri: &str, method: &str, headers: &HeaderMap, query: &[String], body: Vec<u8>) -> Result<Back, String> {
        // arn:aws:apigateway:region:service:action/Name or :path/some/path
        let mut p = uri.splitn(6, ':').skip(3);
        let (region, service, what) = (p.next().unwrap_or(""), p.next().unwrap_or("").rsplit('.').next().unwrap_or(""), p.next().unwrap_or(""));
        let account = a["account"].as_str().unwrap_or("");
        let back = |status: u16, body: Vec<u8>| { let mut h = HeaderMap::new(); h.insert("content-type", HeaderValue::from_static("application/json")); Back { status, headers: h, body, pattern: status.to_string() } };
        let form = headers.get("content-type").is_some_and(|t| t.as_bytes().starts_with(b"application/x-www-form-urlencoded"));
        if let Some(op) = what.strip_prefix("action/") && !form && crate::own::json_service(service).is_some() {
            let input = serde_json::from_slice(&body).map_err(|e| format!("the request for {service} {op} is not JSON: {e}"))?;
            return Ok(match self.own.json(service, op, region, account, &input).await {
                Ok(v) => back(200, v.to_string().into_bytes()),
                Err((code, m)) => back(400, json!({"__type": code, "message": m}).to_string().into_bytes()),
            });
        }
        let path = format!("/{}", what.strip_prefix("path/").unwrap_or("").trim_start_matches('/'));
        if service == "sqs" {
            // Queues are usually called with form fields.
            let mut fields = parse_form(&String::from_utf8_lossy(&body)).unwrap_or_default();
            fields.extend(parse_form(&query.join("&")).unwrap_or_default());
            let (mut op, mut input, mut attributes) = (what.strip_prefix("action/").unwrap_or("").to_string(), json!({}), json!({}));
            if path.len() > 1 {
                input["QueueUrl"] = json!(format!("http://local{}", path.split('?').next().unwrap_or("")));
            }
            for (k, v) in fields {
                match k.split('.').collect::<Vec<_>>()[..] {
                    ["Action"] => op = v,
                    ["Version"] => {}
                    ["DelaySeconds" | "MaxNumberOfMessages" | "VisibilityTimeout" | "WaitTimeSeconds"] => input[&k] = json!(v.parse::<i64>().unwrap_or(0)),
                    ["MessageAttribute" | "MessageAttributes", n, "Name"] => attributes[n]["name"] = json!(v),
                    ["MessageAttribute" | "MessageAttributes", n, "Value", f] => attributes[n]["value"][f] = json!(v),
                    _ => input[&k] = json!(v),
                }
            }
            for (_, x) in members(&attributes) {
                input["MessageAttributes"][x["name"].as_str().unwrap_or("")] = x["value"].clone();
            }
            return Ok(match self.own.json("sqs", &op, region, account, &input).await {
                Ok(v) => back(200, json!({format!("{op}Response"): {format!("{op}Result"): v, "ResponseMetadata": {"RequestId": uuid::Uuid::new_v4().to_string()}}}).to_string().into_bytes()),
                Err((code, m)) => back(400, json!({"Error": {"Code": code, "Message": m, "Type": "Sender"}}).to_string().into_bytes()),
            });
        }
        let mut list: Vec<(&str, String)> = headers.iter().filter(|(k, _)| *k != "authorization").map(|(k, v)| (k.as_str(), String::from_utf8_lossy(v.as_bytes()).into())).collect();
        let (mut path, mut body) = (path, body);
        if let Some(op) = what.strip_prefix("action/") {
            path = "/".into();
            if !form { list.push(("content-type", "application/x-www-form-urlencoded".into())); }
            body = [format!("Action={op}").into_bytes(), query.join("&").into_bytes(), body].into_iter().filter(|b| !b.is_empty()).collect::<Vec<_>>().join(&b'&');
        } else if !query.is_empty() {
            path = format!("{path}{}{}", if path.contains('?') { "&" } else { "?" }, query.join("&"));
        }
        let r = self.own.request(service, region, account, method, &path, &list, body).await?;
        Ok(Back { status: r.status, pattern: r.status.to_string(), headers: r.headers, body: r.body.to_vec() })
    }
}

/// A mapping expression: `method.request.header.x`, `context.y`, `stageVariables.z` or `'text'`.
fn value(e: &str, c: &Call, params: &Value, context: &Value, variables: &Value) -> Option<Value> {
    if e.starts_with('\'') {
        return Some(json!(e.trim_matches('\'')));
    }
    if let Some(k) = e.strip_prefix("context.") {
        return k.split('.').try_fold(context, |v, k| v.get(k)).filter(|v| !v.is_null()).cloned();
    }
    if let Some(k) = e.strip_prefix("stageVariables.") {
        return variables.get(k).cloned();
    }
    let e = e.strip_prefix("method.")?;
    if let Some(k) = e.strip_prefix("request.multivalueheader.") {
        return super::http::find(&format!("$request.header.{k}"), c, params, context);
    }
    super::http::find(&format!("${}", e.replacen("request.multivaluequerystring.", "request.querystring.", 1)), c, params, context)
}
