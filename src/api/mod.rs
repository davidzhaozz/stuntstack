//! API Gateway: REST APIs, HTTP APIs and WebSocket APIs.
mod auth;
mod http;
mod rest;
mod schema;
mod vtl;
mod ws;

use crate::{Scope, containers::Containers, error::{AwsError, Result}, kv::Kv, lambda::Lambda, own::Own, secrets::pick, util::{iso, now_ms, url_decode}, xray::Xray};
use axum::{body::{Body, to_bytes}, http::{HeaderMap, Method, Request, Response}};
use serde_json::{Map, Value, json};
use std::sync::{Arc, Mutex};

const API: &str = "api";
const KEY: &str = "api-key";
const PLAN: &str = "api-usage-plan";

pub struct Api {
    kv: Arc<Kv>,
    lambda: Arc<Lambda>,
    xray: Arc<Xray>,
    own: Arc<Own>,
    http: reqwest::Client,
    in_container: bool,
    port: String,
    lock: Mutex<()>,
    sockets: ws::Sockets,
    pub recent: crate::recent::Recent,
}

fn bad(m: impl Into<String>) -> AwsError {
    AwsError::new(400, "BadRequestException", m)
}
fn missing(what: &str) -> AwsError {
    AwsError::new(404, "NotFoundException", format!("Invalid {what} identifier specified"))
}
fn conflict(m: impl Into<String>) -> AwsError {
    AwsError::new(409, "ConflictException", m)
}
fn need<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().filter(|s| !s.is_empty()).ok_or_else(|| bad(format!("{k} must be given")))
}
fn reply(status: u16, v: Value) -> Result<Response<Body>> {
    let r = Response::builder().status(status).header("content-type", "application/json");
    Ok(r.body(if status == 204 || status == 202 { Body::empty() } else { Body::from(v.to_string()) }).unwrap())
}
/// Object members, or nothing.
fn members(v: &Value) -> impl Iterator<Item = (&String, &Value)> {
    v.as_object().into_iter().flatten()
}
fn new_id(n: usize) -> Result<String> {
    pick(&"abcdefghijklmnopqrstuvwxyz0123456789".chars().collect::<Vec<_>>(), n)
}

/// A request on its way to an integration.
struct Call {
    method: String,
    /// The path without the stage.
    path: String,
    query: String,
    headers: HeaderMap,
    body: bytes::Bytes,
    domain: String,
    id: String,
    stage: String,
}

impl Call {
    fn header(&self, k: &str) -> Option<&str> {
        self.headers.get(k).and_then(|v| v.to_str().ok())
    }
    /// Every value of each query parameter, in order.
    fn queries(&self) -> Map<String, Value> {
        let mut out: Map<String, Value> = Map::new();
        for (k, v) in crate::util::parse_form(&self.query).unwrap_or_default() {
            out.entry(k).or_insert(json!([])).as_array_mut().unwrap().push(json!(v));
        }
        out
    }
}

impl Api {
    pub fn new(kv: Arc<Kv>, lambda: Arc<Lambda>, xray: Arc<Xray>, own: Arc<Own>, c: &Containers, base: &str) -> Arc<Api> {
        let http = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).connect_timeout(std::time::Duration::from_secs(5)).build().expect("HTTP client");
        let port = base.rsplit(':').next().filter(|p| p.bytes().all(|b| b.is_ascii_digit())).map_or(c.port.to_string(), String::from);
        Arc::new(Api { kv, lambda, xray, own, http, in_container: c.in_container, port, lock: Mutex::default(), sockets: Default::default(), recent: Default::default() })
    }

    pub async fn handle(&self, req: Request<Body>, query: Vec<(String, String)>, scope: &Scope) -> Response<Body> {
        let go = async {
            let method = req.method().clone();
            let path: Vec<String> = req.uri().path().trim_matches('/').split('/').map(|p| url_decode(p).unwrap_or_default()).collect();
            let raw = to_bytes(req.into_body(), 10 << 20).await.map_err(|_| bad("The request is too large"))?;
            let input: Value = if raw.is_empty() { json!({}) } else { serde_json::from_slice(&raw).map_err(|e| bad(format!("The request is not valid JSON: {e}")))? };
            let p: Vec<&str> = path.iter().map(String::as_str).collect();
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            if p[0] == "v2" { self.manage_two(&method, &p[1..], &query, &input, scope) } else { self.manage_one(&method, &p, &query, &input, scope) }
        };
        go.await.unwrap_or_else(|e: AwsError| e.json_response())
    }

    fn mine(&self, id: &str, scope: &Scope, rest: bool) -> Result<Value> {
        self.kv.get(API, id)?.filter(|a| a["region"] == scope.region && a["account"] == scope.account() && (a["type"] == "REST") == rest).ok_or_else(|| missing(if rest { "REST API" } else { "API" }))
    }
    fn save(&self, a: &Value) -> Result<()> {
        self.kv.put(API, a["id"].as_str().unwrap_or(""), a)
    }
    fn endpoint(&self, a: &Value, ws: bool) -> String {
        format!("{}://{}.execute-api.{}.localhost:{}", if ws { "ws" } else { "http" }, a["id"].as_str().unwrap_or(""), a["region"].as_str().unwrap_or(""), self.port)
    }

    // ---- tags, the same for both versions ----

    fn tags(&self, method: &Method, arn: &str, query: &[(String, String)], input: &Value, scope: &Scope) -> Result<Response<Body>> {
        let change = |tags: &mut serde_json::Map<String, Value>| match *method {
            Method::DELETE => tags.retain(|k, _| !query.iter().any(|(n, v)| n == "tagKeys" && v == k)),
            _ => tags.extend(input["tags"].as_object().cloned().unwrap_or_default()),
        };
        if let Some((table, id)) = arn.split_once("/apikeys/").map(|a| (KEY, a.1)).or(arn.split_once("/usageplans/").map(|a| (PLAN, a.1))) {
            let mut x = self.kv.get(table, id)?.filter(|x| x["Place"] == json!([scope.region, scope.account()])).ok_or_else(|| missing(if table == KEY { "API Key" } else { "Usage Plan" }))?;
            if !x["tags"].is_object() {
                x["tags"] = json!({});
            }
            if *method == Method::GET {
                return reply(200, json!({"tags": x["tags"]}));
            }
            change(x["tags"].as_object_mut().unwrap());
            self.kv.put(table, id, &x)?;
            return reply(204, Value::Null);
        }
        let rest = arn.contains("/restapis/");
        let mut parts = arn.split('/').skip_while(|p| *p != "restapis" && *p != "apis").skip(1);
        let mut a = self.mine(parts.next().unwrap_or(""), scope, rest)?;
        let stage = parts.nth(1).map(String::from);
        let holder = match &stage { Some(s) => &mut a["stages"][s], None => &mut a["about"] };
        if holder.is_null() {
            return Err(missing("stage"));
        }
        if !holder["tags"].is_object() {
            holder["tags"] = json!({});
        }
        let tags = holder["tags"].as_object_mut().unwrap();
        if *method == Method::GET {
            return reply(200, json!({"tags": tags}));
        }
        change(tags);
        self.save(&a)?;
        reply(204, Value::Null)
    }

    // ---- HTTP and WebSocket APIs (version 2) ----

    fn manage_two(&self, method: &Method, p: &[&str], query: &[(String, String)], input: &Value, scope: &Scope) -> Result<Response<Body>> {
        let (get, post, patch, delete) = (method == Method::GET, method == Method::POST, method == Method::PATCH, method == Method::DELETE);
        let unknown = || Err(AwsError::not_implemented(format!("apigatewayv2: {method} /{}", p.join("/"))));
        let list = |all: Vec<Value>| {
            let q = |k: &str| query.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
            let from: usize = q("nextToken").map_or(Ok(0), |t| t.parse().map_err(|_| bad("Invalid nextToken")))?;
            let size = q("maxResults").and_then(|m| m.parse().ok()).unwrap_or(500).clamp(1, 500);
            let mut out = json!({});
            if all.len() > from + size {
                out["nextToken"] = json!((from + size).to_string());
            }
            out["items"] = all.into_iter().skip(from).take(size).collect();
            reply(200, out)
        };
        let show = |a: &Value| {
            let mut s = a["about"].clone();
            s["apiId"] = a["id"].clone();
            s["apiEndpoint"] = json!(self.endpoint(a, a["type"] == "WEBSOCKET"));
            s
        };
        match *p {
            ["apis"] if get => list(self.kv.list(API)?.iter().filter(|a| a["type"] != "REST" && a["region"] == scope.region && a["account"] == scope.account()).map(show).collect()),
            ["apis"] if post => {
                let (name, kind) = (need(input, "name")?, need(input, "protocolType")?);
                if !matches!(kind, "HTTP" | "WEBSOCKET") {
                    return Err(bad("protocolType must be HTTP or WEBSOCKET"));
                }
                if kind == "WEBSOCKET" && input["routeSelectionExpression"].is_null() {
                    return Err(bad("routeSelectionExpression must be given for a WebSocket API"));
                }
                let mut about = input.clone();
                for k in ["target", "routeKey", "credentialsArn"] {
                    about.as_object_mut().unwrap().shift_remove(k);
                }
                for (k, v) in [("apiKeySelectionExpression", json!("$request.header.x-api-key")), ("routeSelectionExpression", json!("$request.method $request.path")), ("disableExecuteApiEndpoint", json!(false)), ("tags", json!({}))] {
                    if about[k].is_null() {
                        about[k] = v;
                    }
                }
                (about["name"], about["createdDate"]) = (json!(name), json!(iso(now_ms())));
                let mut a = json!({"id": new_id(10)?, "type": kind, "region": scope.region, "account": scope.account(), "at": now_ms(), "about": about, "routes": {}, "integrations": {}, "stages": {}, "deployments": {}, "authorizers": {}});
                // The quick way: one route to one target, on a stage that updates itself.
                if let Some(t) = input["target"].as_str() {
                    let (i, r) = (new_id(7)?, new_id(7)?);
                    let kind = if t.starts_with("http") { "HTTP_PROXY" } else { "AWS_PROXY" };
                    a["integrations"][&i] = json!({"integrationId": i, "integrationType": kind, "integrationUri": t, "integrationMethod": if kind == "HTTP_PROXY" { "ANY" } else { "POST" }, "payloadFormatVersion": if kind == "HTTP_PROXY" { "1.0" } else { "2.0" }, "connectionType": "INTERNET", "timeoutInMillis": 30000});
                    a["routes"][&r] = json!({"routeId": r, "routeKey": input["routeKey"].as_str().unwrap_or("$default"), "target": format!("integrations/{i}"), "authorizationType": "NONE", "apiKeyRequired": false});
                    a["stages"]["$default"] = json!({"stageName": "$default", "autoDeploy": true, "createdDate": iso(now_ms()), "lastUpdatedDate": iso(now_ms()), "defaultRouteSettings": {"detailedMetricsEnabled": false}, "routeSettings": {}, "stageVariables": {}, "tags": {}});
                }
                self.save(&a)?;
                reply(201, show(&a))
            }
            ["apis"] => Err(AwsError::not_implemented("Importing an API from an OpenAPI file")),
            ["apis", id] => {
                let mut a = self.mine(id, scope, false)?;
                if delete {
                    self.kv.delete(API, id)?;
                    self.sockets.close_api(id);
                    return reply(204, Value::Null);
                }
                if patch {
                    for (k, v) in members(input).filter(|(k, _)| !matches!(k.as_str(), "target" | "routeKey" | "protocolType")) {
                        a["about"][k] = v.clone();
                    }
                    self.save(&a)?;
                } else if !get {
                    return unknown();
                }
                reply(200, show(&a))
            }
            ["apis", id, "cors"] if delete => {
                let mut a = self.mine(id, scope, false)?;
                a["about"].as_object_mut().unwrap().shift_remove("corsConfiguration");
                self.save(&a)?;
                reply(204, Value::Null)
            }
            ["apis", id, kind @ ("routes" | "integrations" | "stages" | "deployments" | "authorizers"), ref rest @ ..] => {
                let mut a = self.mine(id, scope, false)?;
                let label = match kind { "routes" => "routeId", "integrations" => "integrationId", "stages" => "stageName", "deployments" => "deploymentId", _ => "authorizerId" };
                match *rest {
                    [] if get => list(members(&a[kind]).map(|x| x.1.clone()).collect()),
                    [] if post => {
                        let mut x = input.clone();
                        let key = if kind == "stages" { need(input, "stageName")?.to_string() } else { new_id(7)? };
                        if !a[kind][&key].is_null() {
                            return Err(conflict("Stage already exists"));
                        }
                        x[label] = json!(key);
                        self.check_two(&a, kind, &mut x, true)?;
                        a[kind][&key] = x.clone();
                        if kind == "deployments" {
                            // A deployment freezes the routes as they are now.
                            a[kind][&key]["frozen"] = json!({"routes": a["routes"], "integrations": a["integrations"], "authorizers": a["authorizers"]});
                            if let Some(s) = input["stageName"].as_str() {
                                if a["stages"][s].is_null() {
                                    return Err(missing("stage"));
                                }
                                a["stages"][s]["deploymentId"] = json!(key);
                            }
                        }
                        self.save(&a)?;
                        reply(201, plain(x))
                    }
                    [key] => {
                        let mut x = a[kind][key].clone();
                        if x.is_null() {
                            return Err(missing(label.trim_end_matches("Id").trim_end_matches("Name")));
                        }
                        if get {
                            return reply(200, plain(x));
                        }
                        if delete {
                            if kind == "integrations" && members(&a["routes"]).any(|(_, r)| r["target"] == format!("integrations/{key}")) {
                                return Err(conflict(format!("Cannot delete Integration {key} as it is still referenced by a route")));
                            }
                            a[kind].as_object_mut().unwrap().shift_remove(key);
                            self.save(&a)?;
                            return reply(204, Value::Null);
                        }
                        if !patch {
                            return unknown();
                        }
                        for (k, v) in members(input) {
                            // An empty text in a parameter map removes that entry.
                            if let (Some(old), Some(new)) = (x[k].as_object_mut(), v.as_object()) && matches!(k.as_str(), "requestParameters" | "stageVariables" | "requestTemplates" | "routeSettings") {
                                old.extend(new.clone());
                                old.retain(|_, v| v != "");
                            } else {
                                x[k] = v.clone();
                            }
                        }
                        self.check_two(&a, kind, &mut x, false)?;
                        a[kind][key] = x.clone();
                        self.save(&a)?;
                        reply(200, plain(x))
                    }
                    [key, "routeresponses"] if kind == "routes" && !a[kind][key].is_null() => {
                        if get {
                            return list(a[kind][key]["responses"].as_array().cloned().unwrap_or_default());
                        }
                        if !post {
                            return unknown();
                        }
                        let mut x = input.clone();
                        x["routeResponseId"] = json!(new_id(7)?);
                        if !a[kind][key]["responses"].is_array() {
                            a[kind][key]["responses"] = json!([]);
                        }
                        a[kind][key]["responses"].as_array_mut().unwrap().push(x.clone());
                        self.save(&a)?;
                        reply(201, x)
                    }
                    [key, "routeresponses", one] if kind == "routes" => {
                        let all = a[kind][key]["responses"].as_array_mut().ok_or_else(|| missing("route response"))?;
                        let i = all.iter().position(|r| r["routeResponseId"] == one).ok_or_else(|| missing("route response"))?;
                        if delete {
                            all.remove(i);
                            self.save(&a)?;
                            return reply(204, Value::Null);
                        }
                        if get { reply(200, all[i].clone()) } else { unknown() }
                    }
                    _ => unknown(),
                }
            }
            ["tags", arn] => self.tags(method, arn, query, input, scope),
            _ => unknown(),
        }
    }

    /// Fills in defaults and refuses settings that cannot work here.
    fn check_two(&self, a: &Value, kind: &str, x: &mut Value, new: bool) -> Result<()> {
        let default = |x: &mut Value, k: &str, v: Value| if x[k].is_null() { x[k] = v };
        let ws = a["type"] == "WEBSOCKET";
        match kind {
            "routes" => {
                let key = need(x, "routeKey")?.to_string();
                let id = x["routeId"].clone();
                if members(&a["routes"]).any(|(_, r)| r["routeKey"] == key.as_str() && r["routeId"] != id) {
                    return Err(conflict(format!("Route with key {key} already exists for this API")));
                }
                let fine = ws || key == "$default" || key.split_once(' ').is_some_and(|(m, p)| ["ANY", "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"].contains(&m) && p.starts_with('/'));
                if !fine {
                    return Err(bad(format!("The provided route key is not formatted properly for HTTP protocol. Format should be \"<HTTP METHOD> /<RESOURCE PATH>\" or \"$default\": {key}")));
                }
                if let Some(t) = x["target"].as_str() && t.strip_prefix("integrations/").is_none_or(|i| a["integrations"][i].is_null()) {
                    return Err(bad(format!("Invalid target {t}: the integration does not exist")));
                }
                default(x, "authorizationType", json!("NONE"));
                default(x, "apiKeyRequired", json!(false));
                match x["authorizationType"].as_str().unwrap_or("") {
                    "JWT" | "CUSTOM" if x["authorizerId"].as_str().is_none_or(|i| a["authorizers"][i].is_null()) => return Err(bad("The route needs an authorizer that exists")),
                    "JWT" | "CUSTOM" | "NONE" | "AWS_IAM" => {}
                    t => return Err(bad(format!("Invalid authorizationType {t}"))),
                }
            }
            "integrations" => {
                let t = need(x, "integrationType")?.to_string();
                if t == "AWS" || (t == "HTTP" && !ws) || t == "MOCK" && !ws {
                    return Err(if ws { AwsError::not_implemented("The WebSocket integration type AWS") } else { bad("HTTP APIs support only AWS_PROXY and HTTP_PROXY integrations") });
                }
                if x["connectionType"] == "VPC_LINK" {
                    return Err(AwsError::not_implemented("VPC links"));
                }
                let sub = x["integrationSubtype"].as_str().map(String::from);
                if let Some(s) = &sub && !matches!(s.as_str(), "SQS-SendMessage" | "SQS-ReceiveMessage" | "SQS-DeleteMessage" | "SQS-PurgeQueue" | "EventBridge-PutEvents" | "StepFunctions-StartExecution" | "StepFunctions-StartSyncExecution" | "StepFunctions-StopExecution") {
                    return Err(AwsError::not_implemented(format!("The integration {s}")));
                }
                if sub.is_none() && t != "MOCK" {
                    need(x, "integrationUri")?;
                }
                if t == "AWS_PROXY" && sub.is_none() && !ws && x["payloadFormatVersion"].is_null() {
                    return Err(bad("PayloadFormatVersion is a required parameter for integration type AWS_PROXY"));
                }
                default(x, "payloadFormatVersion", json!("1.0"));
                default(x, "connectionType", json!("INTERNET"));
                default(x, "timeoutInMillis", json!(if ws { 29000 } else { 30000 }));
                if t == "AWS_PROXY" {
                    default(x, "integrationMethod", json!("POST"));
                }
                if !x["timeoutInMillis"].as_u64().is_some_and(|n| (50..=30000).contains(&n)) {
                    return Err(bad("timeoutInMillis must be between 50 and 30000"));
                }
            }
            "stages" => {
                for (k, v) in [("autoDeploy", json!(false)), ("defaultRouteSettings", json!({"detailedMetricsEnabled": false})), ("routeSettings", json!({})), ("stageVariables", json!({})), ("tags", json!({})), ("createdDate", json!(iso(now_ms())))] {
                    default(x, k, v);
                }
                x["lastUpdatedDate"] = json!(iso(now_ms()));
                if let Some(d) = x["deploymentId"].as_str() && a["deployments"][d].is_null() {
                    return Err(bad("Invalid deployment identifier specified"));
                }
            }
            "deployments" if new => {
                x.as_object_mut().unwrap().shift_remove("stageName");
                (x["deploymentStatus"], x["createdDate"], x["autoDeployed"]) = (json!("DEPLOYED"), json!(iso(now_ms())), json!(false));
            }
            "authorizers" => {
                need(x, "name")?;
                match need(x, "authorizerType")? {
                    "JWT" if !ws => {
                        need(&x["jwtConfiguration"], "issuer")?;
                    }
                    "REQUEST" => {
                        need(x, "authorizerUri")?;
                    }
                    t => return Err(bad(format!("Invalid authorizerType {t}"))),
                }
            }
            _ => {}
        }
        Ok(())
    }

    // ---- REST APIs (version 1) ----

    fn manage_one(&self, method: &Method, p: &[&str], query: &[(String, String)], input: &Value, scope: &Scope) -> Result<Response<Body>> {
        let (get, post, put, patch, delete) = (method == Method::GET, method == Method::POST, method == Method::PUT, method == Method::PATCH, method == Method::DELETE);
        let unknown = || Err(AwsError::not_implemented(format!("apigateway: {method} /{}", p.join("/"))));
        let q = |k: &str| query.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        let list = |all: Vec<Value>| {
            let from: usize = q("position").map_or(Ok(0), |t| t.parse().map_err(|_| bad("Invalid position")))?;
            let size = q("limit").and_then(|m| m.parse().ok()).unwrap_or(500).clamp(1, 500);
            let mut out = json!({});
            if all.len() > from + size {
                out["position"] = json!((from + size).to_string());
            }
            out["item"] = all.into_iter().skip(from).take(size).collect();
            reply(200, out)
        };
        let now = || json!(now_ms() / 1000);
        let show = |a: &Value| {
            let mut s = a["about"].clone();
            (s["id"], s["rootResourceId"]) = (a["id"].clone(), a["root"].clone());
            s
        };
        match *p {
            ["restapis"] if get => list(self.kv.list(API)?.iter().filter(|a| a["type"] == "REST" && a["region"] == scope.region && a["account"] == scope.account()).map(show).collect()),
            ["restapis"] if post => {
                if q("mode") == Some("import") {
                    return Err(AwsError::not_implemented("Importing an API from an OpenAPI file"));
                }
                need(input, "name")?;
                if !input["cloneFrom"].is_null() {
                    return Err(AwsError::not_implemented("Cloning an API"));
                }
                let mut about = input.clone();
                about["createdDate"] = now();
                for (k, v) in [("apiKeySource", json!("HEADER")), ("endpointConfiguration", json!({"types": ["EDGE"]})), ("disableExecuteApiEndpoint", json!(false)), ("tags", json!({}))] {
                    if about[k].is_null() {
                        about[k] = v;
                    }
                }
                let root = new_id(10)?;
                let a = json!({"id": new_id(10)?, "type": "REST", "region": scope.region, "account": scope.account(), "at": now_ms(), "root": root, "about": about, "resources": {root.clone(): {"id": root, "path": "/"}}, "stages": {}, "deployments": {}, "authorizers": {}, "requestvalidators": {}, "gatewayresponses": {},
                    "models": {"Empty": {"id": new_id(6)?, "name": "Empty", "contentType": "application/json", "description": "This is a default empty schema model", "schema": "{\n  \"$schema\": \"http://json-schema.org/draft-04/schema#\",\n  \"title\" : \"Empty Schema\",\n  \"type\" : \"object\"\n}"},
                        "Error": {"id": new_id(6)?, "name": "Error", "contentType": "application/json", "description": "This is a default error schema model", "schema": "{\"$schema\": \"http://json-schema.org/draft-04/schema#\", \"title\": \"Error Schema\", \"type\": \"object\", \"properties\": {\"message\": {\"type\": \"string\"}}}"}}});
                self.save(&a)?;
                reply(201, show(&a))
            }
            ["restapis", id] => {
                let mut a = self.mine(id, scope, true)?;
                if delete {
                    self.kv.delete(API, id)?;
                    return reply(202, Value::Null);
                }
                if put {
                    return Err(AwsError::not_implemented("Importing an API from an OpenAPI file"));
                }
                if patch {
                    apply(&mut a["about"], input)?;
                    self.save(&a)?;
                }
                reply(200, show(&a))
            }
            ["restapis", id, "resources", ref rest @ ..] => {
                let mut a = self.mine(id, scope, true)?;
                let view = |r: &Value, full: bool| {
                    let mut r = r.clone();
                    let names: Vec<String> = members(&r["resourceMethods"]).map(|(k, _)| k.clone()).collect();
                    if !full && !names.is_empty() {
                        r["resourceMethods"] = names.into_iter().map(|k| (k, json!({}))).collect::<Map<_, _>>().into();
                    }
                    r
                };
                let full = q("embed").is_some_and(|e| e.contains("methods"));
                match *rest {
                    [] if get => list(members(&a["resources"]).map(|(_, r)| view(r, full)).collect()),
                    [r] | [r, ..] if a["resources"][r].is_null() => Err(missing("Resource")),
                    [r] if get => reply(200, view(&a["resources"][r], full)),
                    [r] if post => {
                        let part = need(input, "pathPart")?;
                        let brace = part.starts_with('{') && part.ends_with('}');
                        if !brace && !part.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-:$~@%+".contains(&b)) {
                            return Err(bad("Resource's path part only allow a-zA-Z0-9._-: or a valid greedy path variable and curly braces at the beginning and the end."));
                        }
                        let up = a["resources"][r]["path"].as_str().unwrap_or("").to_string();
                        if up.ends_with("+}") {
                            return Err(bad("Cannot create a child of a resource with a greedy path variable."));
                        }
                        if members(&a["resources"]).any(|(_, x)| x["parentId"] == r && x["pathPart"] == part) {
                            return Err(conflict("Another resource with the same parent already has this name: ".to_string() + part));
                        }
                        let n = new_id(6)?;
                        let x = json!({"id": n, "parentId": r, "pathPart": part, "path": format!("{}/{part}", up.trim_end_matches('/'))});
                        a["resources"][&n] = x.clone();
                        self.save(&a)?;
                        reply(201, x)
                    }
                    [r] if delete => {
                        if r == a["root"] {
                            return Err(bad("Root resource can not be deleted"));
                        }
                        let base = format!("{}/", a["resources"][r]["path"].as_str().unwrap_or(""));
                        a["resources"].as_object_mut().unwrap().retain(|k, x| k != r && !x["path"].as_str().unwrap_or("").starts_with(&base));
                        self.save(&a)?;
                        reply(202, Value::Null)
                    }
                    [r, "methods", m, ref rest @ ..] => {
                        let at = &mut a["resources"][r]["resourceMethods"];
                        if rest.is_empty() && put {
                            if !["ANY", "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"].contains(&m) {
                                return Err(bad("Invalid HTTP method specified"));
                            }
                            if !at[m].is_null() {
                                return Err(conflict("Method already exists for this resource"));
                            }
                            let mut x = input.clone();
                            let kind = need(input, "authorizationType")?;
                            if kind == "COGNITO_USER_POOLS" {
                                return Err(AwsError::not_implemented("Cognito authorizers"));
                            }
                            x["httpMethod"] = json!(m);
                            if x["apiKeyRequired"].is_null() {
                                x["apiKeyRequired"] = json!(false);
                            }
                            at[m] = x.clone();
                            self.save(&a)?;
                            return reply(201, x);
                        }
                        if at[m].is_null() {
                            return Err(missing("Method"));
                        }
                        let x = &mut at[m];
                        let (holder, key): (&mut Value, String) = match *rest {
                            [] => (x, String::new()),
                            ["responses", code] => (&mut x["methodResponses"], code.into()),
                            ["integration"] => (x, "methodIntegration".into()),
                            ["integration", "responses", code] => {
                                if x["methodIntegration"].is_null() {
                                    return Err(missing("Integration"));
                                }
                                (&mut x["methodIntegration"]["integrationResponses"], code.into())
                            }
                            _ => return unknown(),
                        };
                        if put {
                            let mut new = input.clone();
                            match *rest {
                                ["integration"] => {
                                    check_one(&mut new)?;
                                    new["cacheNamespace"] = json!(r);
                                }
                                _ => new["statusCode"] = json!(key),
                            }
                            holder[&key] = new.clone();
                            self.save(&a)?;
                            return reply(201, new);
                        }
                        let one = if key.is_empty() { &mut *holder } else { &mut holder[&key] };
                        if one.is_null() {
                            return Err(missing(if rest[0] == "integration" { "Integration" } else { "Response status code" }));
                        }
                        if get {
                            return reply(200, one.clone());
                        }
                        if patch {
                            apply(one, input)?;
                            let shown = one.clone();
                            self.save(&a)?;
                            return reply(200, shown);
                        }
                        if delete {
                            if key.is_empty() { a["resources"][r]["resourceMethods"].as_object_mut().unwrap().shift_remove(m); } else { holder.as_object_mut().unwrap().shift_remove(&key); }
                            self.save(&a)?;
                            return reply(204, Value::Null);
                        }
                        unknown()
                    }
                    _ => unknown(),
                }
            }
            ["restapis", id, "gatewayresponses", ref rest @ ..] => {
                let mut a = self.mine(id, scope, true)?;
                match *rest {
                    [] if get => list(members(&a["gatewayresponses"]).map(|x| x.1.clone()).collect()),
                    [k] if put => {
                        let mut x = input.clone();
                        (x["responseType"], x["defaultResponse"]) = (json!(k), json!(false));
                        a["gatewayresponses"][k] = x.clone();
                        self.save(&a)?;
                        reply(201, x)
                    }
                    [k] if get => if a["gatewayresponses"][k].is_null() { reply(200, json!({"responseType": k, "defaultResponse": true})) } else { reply(200, a["gatewayresponses"][k].clone()) },
                    [k] if delete => {
                        a["gatewayresponses"].as_object_mut().unwrap().shift_remove(k);
                        self.save(&a)?;
                        reply(202, Value::Null)
                    }
                    _ => unknown(),
                }
            }
            ["restapis", id, kind @ ("stages" | "deployments" | "authorizers" | "models" | "requestvalidators"), ref rest @ ..] => {
                let mut a = self.mine(id, scope, true)?;
                match *rest {
                    [] if get => {
                        let all = members(&a[kind]).map(|x| plain(x.1.clone())).collect::<Vec<_>>();
                        // Stages are the one list with another name.
                        if kind == "stages" { reply(200, json!({"item": all})) } else { list(all) }
                    }
                    [] if post => {
                        let mut x = input.clone();
                        let key = match kind { "stages" => need(input, "stageName")?.to_string(), "models" => need(input, "name")?.to_string(), _ => new_id(6)? };
                        if !a[kind][&key].is_null() {
                            return Err(conflict(if kind == "stages" { "Stage already exists" } else { "Model name already exists for this REST API" }));
                        }
                        match kind {
                            "stages" => {
                                if a["deployments"][need(input, "deploymentId")?].is_null() {
                                    return Err(bad("Deployment id does not exist"));
                                }
                                stage_defaults(&mut x);
                            }
                            "deployments" => {
                                if !members(&a["resources"]).any(|(_, r)| members(&r["resourceMethods"]).next().is_some()) {
                                    return Err(bad("The REST API doesn't contain any methods"));
                                }
                                if members(&a["resources"]).any(|(_, r)| members(&r["resourceMethods"]).any(|(_, m)| m["methodIntegration"].is_null())) {
                                    return Err(bad("No integration defined for method"));
                                }
                                let stage = x["stageName"].take();
                                x = json!({"id": key, "description": input["description"].as_str().unwrap_or(""), "createdDate": now(), "frozen": {"resources": a["resources"], "authorizers": a["authorizers"], "models": a["models"], "requestvalidators": a["requestvalidators"], "gatewayresponses": a["gatewayresponses"]}});
                                if let Some(s) = stage.as_str().filter(|s| !s.is_empty()) {
                                    if a["stages"][s].is_null() {
                                        let mut n = json!({"stageName": s, "description": input["stageDescription"].as_str().unwrap_or(""), "variables": input["variables"], "tracingEnabled": input["tracingEnabled"]});
                                        stage_defaults(&mut n);
                                        a["stages"][s] = n;
                                    }
                                    (a["stages"][s]["deploymentId"], a["stages"][s]["lastUpdatedDate"]) = (json!(key), now());
                                }
                            }
                            "authorizers" => {
                                x["id"] = json!(key);
                                match need(input, "type")? {
                                    "TOKEN" | "REQUEST" => drop(need(input, "authorizerUri")?),
                                    _ => return Err(AwsError::not_implemented("Cognito authorizers")),
                                }
                            }
                            _ => x["id"] = json!(if kind == "models" { new_id(6)? } else { key.clone() }),
                        }
                        a[kind][&key] = x.clone();
                        self.save(&a)?;
                        reply(201, plain(x))
                    }
                    [key] => {
                        let x = &mut a[kind][key];
                        if x.is_null() {
                            return Err(missing(match kind { "stages" => "stage", "deployments" => "Deployment", "authorizers" => "Authorizer", "models" => "model", _ => "Request Validator" }));
                        }
                        if get {
                            return reply(200, plain(x.clone()));
                        }
                        if delete {
                            if kind == "deployments" && members(&a["stages"]).any(|(_, s)| s["deploymentId"] == key) {
                                return Err(bad("Active stages pointing to this deployment must be moved or deleted"));
                            }
                            a[kind].as_object_mut().unwrap().shift_remove(key);
                            self.save(&a)?;
                            return reply(202, Value::Null);
                        }
                        if !patch {
                            return unknown();
                        }
                        apply(x, input)?;
                        if kind == "stages" {
                            x["lastUpdatedDate"] = now();
                        }
                        let shown = plain(x.clone());
                        self.save(&a)?;
                        reply(200, shown)
                    }
                    [_, "cache", ..] if delete => reply(202, Value::Null),
                    _ => unknown(),
                }
            }
            ["apikeys"] if post => {
                let id = new_id(10)?;
                let value = input["value"].as_str().map_or_else(|| pick(&"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789".chars().collect::<Vec<_>>(), 40), |v| Ok(v.into()))?;
                if self.kv.list(KEY)?.iter().any(|k| k["value"] == value.as_str()) {
                    return Err(conflict("API Key already exists"));
                }
                let k = json!({"id": id, "value": value, "name": input["name"].as_str().unwrap_or(""), "description": input["description"].as_str().unwrap_or(""), "enabled": input["enabled"] != false, "createdDate": now(), "lastUpdatedDate": now(), "stageKeys": [], "tags": input["tags"].as_object().cloned().unwrap_or_default(), "Place": [scope.region, scope.account()]});
                self.kv.put(KEY, &id, &k)?;
                reply(201, plain(k))
            }
            ["usageplans"] if post => {
                need(input, "name")?;
                let id = new_id(6)?;
                let mut x = input.clone();
                (x["id"], x["Keys"], x["Place"]) = (json!(id), json!([]), json!([scope.region, scope.account()]));
                if x["apiStages"].is_null() {
                    x["apiStages"] = json!([]);
                }
                self.kv.put(PLAN, &id, &x)?;
                reply(201, plain(x))
            }
            [kind @ ("apikeys" | "usageplans"), ref rest @ ..] => {
                let table = if kind == "apikeys" { KEY } else { PLAN };
                let here = json!([scope.region, scope.account()]);
                let hide = |mut k: Value, value: bool| {
                    if kind == "apikeys" && !value {
                        k.as_object_mut().unwrap().shift_remove("value");
                    }
                    plain(k)
                };
                let Some(id) = rest.first() else {
                    if !get {
                        return unknown();
                    }
                    let name = q("name").unwrap_or("");
                    return list(self.kv.list(table)?.into_iter().filter(|x| x["Place"] == here && x["name"].as_str().is_some_and(|n| n.starts_with(name)) && q("keyId").is_none_or(|k| x["Keys"].as_array().is_some_and(|a| a.iter().any(|y| y == k)))).map(|x| hide(x, q("includeValues") == Some("true"))).collect());
                };
                let mut x = self.kv.get(table, id)?.filter(|x| x["Place"] == here).ok_or_else(|| missing(if kind == "apikeys" { "API Key" } else { "Usage Plan" }))?;
                match rest[1..] {
                    [] if get => reply(200, hide(x, q("includeValue") == Some("true"))),
                    [] if delete => {
                        self.kv.delete(table, id)?;
                        reply(202, Value::Null)
                    }
                    [] if patch => {
                        apply(&mut x, input)?;
                        self.kv.put(table, id, &x)?;
                        reply(200, hide(x, false))
                    }
                    ["keys"] if post => {
                        let k = self.kv.get(KEY, need(input, "keyId")?)?.ok_or_else(|| missing("API Key"))?;
                        let all = x["Keys"].as_array_mut().unwrap();
                        if all.contains(&k["id"]) {
                            return Err(conflict(format!("Usage Plan {id} already has the API Key")));
                        }
                        all.push(k["id"].clone());
                        self.kv.put(PLAN, id, &x)?;
                        reply(201, json!({"id": k["id"], "type": "API_KEY", "value": k["value"], "name": k["name"]}))
                    }
                    ["keys"] if get => {
                        let mut all = vec![];
                        for k in x["Keys"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                            if let Some(k) = self.kv.get(KEY, k)? {
                                all.push(json!({"id": k["id"], "type": "API_KEY", "value": k["value"], "name": k["name"]}));
                            }
                        }
                        list(all)
                    }
                    ["keys", k] if get || delete => {
                        if !x["Keys"].as_array().is_some_and(|a| a.iter().any(|y| y == k)) {
                            return Err(missing("Usage Plan Key"));
                        }
                        if get {
                            let k = self.kv.get(KEY, k)?.ok_or_else(|| missing("API Key"))?;
                            return reply(200, json!({"id": k["id"], "type": "API_KEY", "value": k["value"], "name": k["name"]}));
                        }
                        x["Keys"].as_array_mut().unwrap().retain(|y| y != k);
                        self.kv.put(PLAN, id, &x)?;
                        reply(202, Value::Null)
                    }
                    _ => unknown(),
                }
            }
            ["account"] if get || patch => reply(200, json!({"throttleSettings": {"burstLimit": 5000, "rateLimit": 10000.0}, "features": ["UsagePlans"], "apiKeyVersion": "4"})),
            ["tags", arn] => self.tags(method, arn, query, input, scope),
            _ => unknown(),
        }
    }

    // ---- requests to the APIs themselves ----

    /// Answers a request to an API's own address.
    pub async fn serve(self: &Arc<Self>, id: &str, path: &str, domain: &str, req: Request<Body>) -> Response<Body> {
        let a = match self.kv.get(API, id) {
            Ok(Some(a)) => a,
            _ => return crate::httpevent::problem(404, "Not Found"),
        };
        if a["type"] == "WEBSOCKET" {
            return self.socket(a, path, domain, req).await;
        }
        let (head, body) = req.into_parts();
        let Ok(body) = to_bytes(body, 10 << 20).await else { return crate::httpevent::problem(413, "Request Too Long") };
        // The stage comes first in the path, unless it is $default.
        let (first, rest) = path.trim_start_matches('/').split_once('/').map_or((path.trim_start_matches('/'), "/".to_string()), |(f, r)| (f, format!("/{r}")));
        let (stage, path) = if !a["stages"][first].is_null() && first != "$default" { (first, rest) } else { ("$default", path.to_string()) };
        let c = Call { method: head.method.to_string(), path, query: head.uri.query().unwrap_or("").into(), headers: head.headers, body, domain: domain.into(), id: uuid::Uuid::new_v4().to_string(), stage: stage.into() };
        let began = now_ms();
        let r = if a["type"] == "REST" { self.rest(&a, &c).await } else { self.http_api(&a, &c).await };
        self.recent.add(&c.id, json!({"api": id, "at": iso(began), "method": c.method, "path": c.path, "stage": c.stage, "status": r.status().as_u16(), "ms": now_ms() - began}));
        r
    }

    /// Which version of the API a stage shows.
    fn frozen(a: &Value, stage: &Value) -> Value {
        if stage["autoDeploy"] == true { a.clone() } else { a["deployments"][stage["deploymentId"].as_str().unwrap_or("")]["frozen"].clone() }
    }
}

/// Removes what is only for us; those names are "frozen" or start with a capital letter.
fn plain(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.retain(|k, v| k != "frozen" && !k.starts_with(char::is_uppercase) && !v.is_null() && k != "responses");
    }
    v
}

fn stage_defaults(s: &mut Value) {
    for (k, v) in [("cacheClusterEnabled", json!(false)), ("cacheClusterStatus", json!("NOT_AVAILABLE")), ("methodSettings", json!({})), ("tracingEnabled", json!(false)), ("createdDate", json!(now_ms() / 1000)), ("lastUpdatedDate", json!(now_ms() / 1000)), ("variables", json!({})), ("tags", json!({}))] {
        if s[k].is_null() {
            s[k] = v;
        }
    }
}

/// Checks a REST integration. PutIntegration calls its fields by other names than it returns.
fn check_one(i: &mut Value) -> Result<()> {
    let kind = need(i, "type")?.to_string();
    if !["AWS", "AWS_PROXY", "HTTP", "HTTP_PROXY", "MOCK"].contains(&kind.as_str()) {
        return Err(bad("Invalid integration type"));
    }
    if i["connectionType"] == "VPC_LINK" {
        return Err(AwsError::not_implemented("VPC links"));
    }
    if kind != "MOCK" {
        need(i, "uri")?;
        if i["httpMethod"].is_null() {
            return Err(bad("Enumeration value for HttpMethod must be non-empty"));
        }
    }
    for (k, v) in [("passthroughBehavior", json!("WHEN_NO_MATCH")), ("timeoutInMillis", json!(29000)), ("cacheKeyParameters", json!([]))] {
        if i[k].is_null() {
            i[k] = v;
        }
    }
    if !i["timeoutInMillis"].as_u64().is_some_and(|n| (50..=300_000).contains(&n)) {
        return Err(bad("Timeout should be between 50 ms and 29000 ms"));
    }
    Ok(())
}

/// Applies `patchOperations`, the way REST APIs are updated.
fn apply(x: &mut Value, input: &Value) -> Result<()> {
    for o in input["patchOperations"].as_array().into_iter().flatten() {
        let (op, path) = (need(o, "op")?, need(o, "path")?);
        let mut keys: Vec<String> = path.trim_start_matches('/').split('/').map(|k| k.replace("~1", "/").replace("~0", "~")).collect();
        let text = o["value"].as_str().unwrap_or("");
        // Settings for methods have paths of their own: /{resource}/{method}/{group}/{name}
        if keys.len() == 4 && !x["methodSettings"].is_null() {
            let name = match (keys[2].as_str(), keys[3].as_str()) {
                ("logging", "loglevel") => "loggingLevel", ("logging", "dataTrace") => "dataTraceEnabled", ("metrics", "enabled") => "metricsEnabled", ("throttling", "rateLimit") => "throttlingRateLimit", ("throttling", "burstLimit") => "throttlingBurstLimit",
                ("caching", "enabled") => "cachingEnabled", ("caching", "ttlInSeconds") => "cacheTtlInSeconds", ("caching", "dataEncrypted") => "cacheDataEncrypted", _ => return Err(bad(format!("Invalid patch path {path}"))),
            };
            keys = vec!["methodSettings".into(), format!("{}/{}", keys[0].trim_start_matches('/'), keys[1]), name.into()];
        }
        if keys[0] == "apiStages" && keys.len() == 1 {
            let (api, stage) = text.split_once(':').ok_or_else(|| bad("apiStages takes the form apiId:stage"))?;
            let all = x["apiStages"].as_array_mut().ok_or_else(|| bad("Invalid patch path"))?;
            all.retain(|s| !(s["apiId"] == api && s["stage"] == stage));
            if op == "add" {
                all.push(json!({"apiId": api, "stage": stage}));
            }
            continue;
        }
        let last = keys.pop().unwrap();
        let mut at = &mut *x;
        for k in &keys {
            at = match at {
                Value::Array(a) => k.parse::<usize>().ok().and_then(|i| a.get_mut(i)).ok_or_else(|| bad(format!("Invalid patch path {path}")))?,
                _ => {
                    if at.is_null() {
                        *at = json!({});
                    }
                    if !at.is_object() {
                        return Err(bad(format!("Invalid patch path {path}")));
                    }
                    &mut at[k]
                }
            };
        }
        if let Value::Array(a) = at {
            // Lists such as binaryMediaTypes are changed by value.
            a.retain(|v| *v != last.as_str() && !(op == "replace" && *v == last.as_str()));
            if op != "remove" {
                a.push(json!(if text.is_empty() { last.as_str() } else { text }));
            }
            continue;
        }
        if at.is_null() && op != "remove" && keys.last().is_some_and(|k| k == "binaryMediaTypes") {
            *at = json!([last]);
            continue;
        }
        if at.is_null() {
            *at = json!({});
        }
        let Some(o) = at.as_object_mut() else { return Err(bad(format!("Invalid patch path {path}"))) };
        if op == "remove" {
            o.shift_remove(&last);
        } else if o.get(&last).is_some_and(Value::is_array) {
            o[&last].as_array_mut().unwrap().push(json!(text));
        } else {
            let numeric = ["timeoutInMillis", "minimumCompressionSize", "authorizerResultTtlInSeconds", "throttlingRateLimit", "throttlingBurstLimit", "burstLimit", "rateLimit", "limit", "offset", "cacheTtlInSeconds"].contains(&last.as_str());
            let truth = last.ends_with("Enabled") || ["enabled", "apiKeyRequired", "disableExecuteApiEndpoint", "validateRequestBody", "validateRequestParameters", "cacheDataEncrypted"].contains(&last.as_str()) || keys.last().is_some_and(|k| k == "requestParameters") && last.starts_with("method.");
            let v = if (numeric || truth) && let Ok(v) = serde_json::from_str(text) { v } else { json!(text) };
            o.insert(last, v);
        }
    }
    Ok(())
}
