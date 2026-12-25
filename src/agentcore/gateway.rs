//! AgentCore Gateway: turns functions, web APIs and other MCP servers into tools for agents.
use super::{auth, identity::Identity, invalid, missing, more, openapi, reply};
use crate::{Scope, containers::Containers, error::{AwsError, Result, err}, kv::Kv, lambda::{Lambda, Options}, model::Model, own::Own, recent::Recent, util::{iso, now_ms, parse_form, reach, url_encode, url_part}};
use axum::{body::{Body, to_bytes}, http::{HeaderMap, HeaderValue, Method, Request, Response}};
use base64::{Engine, prelude::BASE64_STANDARD as B64};
use serde_json::{Map, Value, json};
use std::{collections::HashMap, sync::{Arc, Mutex}, time::{Duration, Instant}};

pub const GATEWAY: &str = "agentcore-gateway";
const TARGET: &str = "agentcore-target";
const SEARCH: &str = "x_amz_bedrock_agentcore_search";
/// Every version of MCP that AWS's gateways speak, oldest first.
const VERSIONS: [&str; 4] = ["2025-03-26", "2025-06-18", "2025-11-25", "2026-07-28"];
const PAGE: usize = 100;

pub struct Gateway {
    kv: Arc<Kv>,
    own: Arc<Own>,
    lambda: Arc<Lambda>,
    model: Arc<Model>,
    identity: Arc<Identity>,
    http: reqwest::Client,
    in_container: bool,
    /// The address others use for this emulator, and the one it can use itself.
    base: String,
    inside: String,
    lock: Mutex<()>,
    sessions: Mutex<HashMap<String, i64>>,
    pub recent: Recent,
}

fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
fn items(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}
fn set(v: &Value) -> bool {
    !v.is_null()
}
fn public(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() { o.retain(|k, v| !k.starts_with(char::is_uppercase) && !v.is_null()) }
    v
}
/// Letters and numbers, with single hyphens between them.
fn good_name(n: &str, most: usize) -> bool {
    !n.is_empty() && n.len() <= most && !n.starts_with('-') && !n.contains("--") && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// What went wrong with a message: a JSON-RPC code, what the caller may read, and extra data.
struct Oops {
    code: i64,
    message: String,
    data: Value,
}
type Tried<T> = std::result::Result<T, Oops>;
/// A fault behind the gateway. Callers see the reason only if the gateway has its DEBUG level set.
fn inner(m: impl Into<String>) -> Oops {
    Oops { code: -32603, message: m.into(), data: Value::Null }
}
fn refused(code: i64, m: impl Into<String>) -> Oops {
    Oops { code, message: m.into(), data: Value::Null }
}
impl From<AwsError> for Oops {
    fn from(e: AwsError) -> Oops { inner(e.message) }
}
impl From<String> for Oops {
    fn from(e: String) -> Oops { inner(e) }
}

/// One caller's request, as targets need to know it.
struct Caller {
    headers: HeaderMap,
    query: Vec<(String, String)>,
    token: Option<String>,
    claims: Value,
    request_id: String,
    scope: Scope,
}
impl Caller {
    fn kept(&self, t: &Value) -> Vec<(String, String)> {
        let meta = &t["metadataConfiguration"]["allowedRequestHeaders"];
        items(meta).filter_map(Value::as_str).filter_map(|h| Some((h.to_string(), self.headers.get(h.to_ascii_lowercase().as_str())?.to_str().ok()?.to_string()))).filter(|h| !h.1.starts_with("AWS4-")).collect()
    }
    fn kept_query(&self, t: &Value) -> Vec<(String, String)> {
        self.query.iter().filter(|q| items(&t["metadataConfiguration"]["allowedQueryParameters"]).any(|a| a == q.0.as_str())).cloned().collect()
    }
}
/// What a target answered, and the headers it may add to the reply.
struct Answer {
    result: Value,
    headers: Vec<(String, String)>,
}
/// Headers and query parameters that prove who the gateway is.
#[derive(Default)]
struct Proof {
    headers: Vec<(String, String)>,
    query: Vec<(String, String)>,
}

fn check_gateway(g: &Value) -> Result<()> {
    for k in ["kmsKeyArn", "policyEngineConfiguration", "domainOverride", "workloadIdentityTemplateArn"] { if set(&g[k]) { return Err(AwsError::not_implemented(format!("The gateway setting {k}"))) } }
    let mcp = &g["protocolConfiguration"]["mcp"];
    if let Some(v) = items(&mcp["supportedVersions"]).find(|v| !VERSIONS.iter().any(|x| *v == x)) { return Err(invalid(format!("The MCP version {v} is not one of {}", VERSIONS.join(", ")))) }
    match text(g, "authorizerType") {
        "CUSTOM_JWT" => auth::check(&g["authorizerConfiguration"])?,
        "AWS_IAM" | "NONE" if set(&g["authorizerConfiguration"]["customJWTAuthorizer"]) => return Err(invalid("authorizerConfiguration goes only with the authorizer type CUSTOM_JWT")),
        "AWS_IAM" | "NONE" => {}
        "AUTHENTICATE_ONLY" => return Err(AwsError::not_implemented("The gateway authorizer type AUTHENTICATE_ONLY")),
        _ => return Err(invalid("authorizerType must be CUSTOM_JWT, AWS_IAM, NONE or AUTHENTICATE_ONLY")),
    }
    let list = &g["interceptorConfigurations"];
    if list.as_array().is_some_and(|l| l.len() > 2) { return Err(invalid("A gateway takes at most two interceptors")) }
    for point in ["REQUEST", "RESPONSE"] { if items(list).filter(|i| items(&i["interceptionPoints"]).any(|p| p == point)).count() > 1 { return Err(invalid(format!("Only one interceptor may handle {point}"))) } }
    for i in items(list) {
        if text(&i["interceptor"]["lambda"], "arn").is_empty() { return Err(invalid("An interceptor needs the ARN of a function")) }
        if i["responseInterceptionMode"] == "STREAM" { return Err(AwsError::not_implemented("The interceptor mode STREAM")) }
    }
    Ok(())
}

fn check_target(t: &Value) -> Result<()> {
    for k in ["privateEndpoint", "certificateConfigurations"] { if set(&t[k]) { return Err(AwsError::not_implemented(format!("The gateway target setting {k}"))) } }
    let c = &t["targetConfiguration"];
    let (family, what, c) = c.as_object().and_then(|o| o.iter().find(|x| x.1.is_object())).and_then(|(f, v)| v.as_object()?.iter().find(|x| x.1.is_object()).map(|(k, v)| (f.as_str(), k.as_str(), v))).ok_or_else(|| invalid("targetConfiguration is required"))?;
    let need = |k: &str| if text(c, k).is_empty() { Err(invalid(format!("{what}.{k} is required"))) } else { Ok(()) };
    match (family, what) {
        ("mcp", "lambda") => { need("lambdaArn")?; if !set(&c["toolSchema"]) { return Err(invalid("lambda.toolSchema is required")) } }
        ("mcp", "openApiSchema") => {}
        ("mcp", "apiGateway") => { need("restApiId")?; need("stage")?; if items(&c["apiGatewayToolConfiguration"]["toolFilters"]).next().is_none() { return Err(invalid("apiGatewayToolConfiguration.toolFilters is required")) } }
        ("mcp", "mcpServer") => { need("endpoint")?; reqwest::Url::parse(text(c, "endpoint")).map_err(|_| invalid("mcpServer.endpoint is not a valid address"))?; }
        ("http", "agentcoreRuntime") => { need("arn")?; if set(&c["schema"]) { return Err(AwsError::not_implemented("The gateway target setting agentcoreRuntime.schema")) } }
        _ => return Err(AwsError::not_implemented(format!("The gateway target type {family}.{what}"))),
    }
    let list = &t["credentialProviderConfigurations"];
    if list.as_array().is_some_and(|l| l.len() > 1) { return Err(invalid("A target takes one credential provider")) }
    for p in items(list) {
        let kind = text(p, "credentialProviderType");
        if ["CALLER_IAM_CREDENTIALS", "JWT_SVID"].contains(&kind) { return Err(AwsError::not_implemented(format!("The gateway credential type {kind}"))) }
        let fits = match what { "lambda" => kind == "GATEWAY_IAM_ROLE", "openApiSchema" => ["API_KEY", "OAUTH", "JWT_PASSTHROUGH"].contains(&kind), "apiGateway" => ["API_KEY", "GATEWAY_IAM_ROLE"].contains(&kind), _ => ["GATEWAY_IAM_ROLE", "OAUTH", "API_KEY", "JWT_PASSTHROUGH"].contains(&kind) };
        if !fits { return Err(invalid(format!("The credential type {kind} cannot be used with a target of type {what}"))) }
        let c = &p["credentialProvider"];
        if kind == "API_KEY" && text(&c["apiKeyCredentialProvider"], "providerArn").is_empty() || kind == "OAUTH" && text(&c["oauthCredentialProvider"], "providerArn").is_empty() { return Err(invalid(format!("The credential type {kind} needs a providerArn"))) }
    }
    Ok(())
}
/// The one kind of target a configuration describes, and its settings.
fn kind_of(t: &Value) -> (&str, &Value) {
    t["targetConfiguration"].as_object().into_iter().flatten().filter_map(|(_, v)| v.as_object()).flatten().find(|x| x.1.is_object()).map_or(("", &Value::Null), |(k, v)| (k.as_str(), v))
}

impl Gateway {
    #[allow(clippy::too_many_arguments)]
    pub fn new(kv: Arc<Kv>, own: Arc<Own>, lambda: Arc<Lambda>, model: Arc<Model>, identity: Arc<Identity>, c: &Containers, base: &str) -> Arc<Gateway> {
        let http = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).connect_timeout(Duration::from_secs(5)).timeout(Duration::from_secs(300)).build().expect("HTTP client");
        Arc::new(Gateway { kv, own, lambda, model, identity, http, in_container: c.in_container, base: base.trim_end_matches('/').into(), inside: format!("http://127.0.0.1:{}", c.port), lock: Mutex::default(), sessions: Mutex::default(), recent: Default::default() })
    }

    fn find(&self, id: &str) -> Result<Value> {
        let id = id.rsplit('/').next().unwrap_or(id);
        self.kv.get(GATEWAY, id)?.ok_or_else(|| missing(&format!("Gateway {id}")))
    }
    fn targets(&self, gateway: &str) -> Result<Vec<Value>> {
        let mut all = self.kv.under(TARGET, &format!("{gateway}/"))?;
        all.sort_by(|a, b| text(a, "createdAt").cmp(text(b, "createdAt")));
        Ok(all)
    }
    fn target(&self, gateway: &str, id: &str) -> Result<Value> {
        self.kv.get(TARGET, &format!("{gateway}/{id}"))?.ok_or_else(|| missing(&format!("Gateway target {id}")))
    }
    fn save(&self, t: &Value) -> Result<()> {
        self.kv.put(TARGET, &format!("{}/{}", text(t, "Gateway"), text(t, "targetId")), t)
    }
    /// The address depends on who asks, since containers know this machine by another name.
    fn address(&self, id: &str, host: Option<&str>) -> String {
        format!("{}/_gateway/{id}/mcp", host.filter(|h| !h.ends_with(".amazonaws.com")).map_or(self.base.clone(), |h| format!("http://{h}")))
    }

    /// Finishes what was interrupted when the emulator stopped.
    pub fn resume(self: &Arc<Self>) {
        for t in self.kv.list(TARGET).unwrap_or_default() { if ["CREATING", "UPDATING", "SYNCHRONIZING"].contains(&text(&t, "status")) { self.prepare(t) } }
    }

    pub async fn route(self: &Arc<Self>, method: &str, s: &[&str], input: Value, query: &[(String, String)], host: Option<&str>, scope: &Scope) -> Result<Response<Body>> {
        let show = |g: Value| { let mut g = g; g["gatewayUrl"] = json!(self.address(text(&g, "gatewayId"), host)); public(g) };
        let paging = json!({"nextToken": query.iter().find(|q| q.0 == "nextToken").map(|q| &q.1), "maxResults": query.iter().find(|q| q.0 == "maxResults").and_then(|q| q.1.parse::<u64>().ok())});
        const SETTINGS: [&str; 9] = ["name", "description", "roleArn", "protocolType", "protocolConfiguration", "authorizerType", "authorizerConfiguration", "interceptorConfigurations", "exceptionLevel"];
        const PARTS: [&str; 5] = ["name", "description", "targetConfiguration", "credentialProviderConfigurations", "metadataConfiguration"];
        let prefix = format!("arn:aws:bedrock-agentcore:{}:{}:gateway/", scope.region, scope.account());
        match (method, s) {
            ("POST", ["gateways"]) => {
                let name = input["name"].as_str().filter(|n| good_name(n, 48)).ok_or_else(|| invalid("name must hold up to 48 letters and numbers, with single hyphens between them"))?;
                if text(&input, "roleArn").is_empty() { return Err(invalid("roleArn is required")) }
                check_gateway(&input)?;
                let _one = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(old) = self.kv.list(GATEWAY)?.into_iter().find(|g| g["name"] == name && text(g, "gatewayArn").starts_with(&prefix)) {
                    if set(&input["clientToken"]) && old["ClientToken"] == input["clientToken"] { return Ok(reply(202, show(old))) }
                    return err(409, "ConflictException", format!("A gateway with name '{name}' already exists"));
                }
                let id = format!("{}-{}", name.to_lowercase(), &uuid::Uuid::new_v4().simple().to_string()[..10]);
                let now = iso(now_ms());
                let mut g = json!({"gatewayArn": format!("{prefix}{id}"), "gatewayId": id, "createdAt": now, "updatedAt": now, "status": "READY", "workloadIdentityDetails": {"workloadIdentityArn": super::identity::workload_arn(scope, &id)}, "ClientToken": input["clientToken"]});
                for k in SETTINGS { g[k] = input[k].clone() }
                self.kv.put(GATEWAY, &id, &g)?;
                super::tag(&self.kv, text(&g, "gatewayArn"), &input["tags"])?;
                g["status"] = json!("CREATING");
                Ok(reply(202, show(g)))
            }
            ("GET", ["gateways"]) => {
                let all = self.kv.list(GATEWAY)?.into_iter().filter(|g| text(g, "gatewayArn").starts_with(&prefix)).map(|g| ["gatewayId", "name", "status", "description", "createdAt", "updatedAt", "authorizerType", "protocolType"].iter().filter(|k| set(&g[**k])).map(|k| (k.to_string(), g[*k].clone())).collect::<Map<_, _>>().into()).collect();
                more("items", all, &paging, 100)
            }
            ("GET", ["gateways", id]) => Ok(reply(200, show(self.find(id)?))),
            ("PUT", ["gateways", id]) => {
                let _one = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                let mut g = self.find(id)?;
                if input["name"] != g["name"] { return Err(invalid("The name of a gateway cannot be changed")) }
                check_gateway(&input)?;
                for k in SETTINGS { g[k] = input[k].clone() }
                g["updatedAt"] = json!(iso(now_ms()));
                self.kv.put(GATEWAY, text(&g, "gatewayId"), &g)?;
                g["status"] = json!("UPDATING");
                Ok(reply(202, show(g)))
            }
            ("DELETE", ["gateways", id]) => {
                let g = self.find(id)?;
                let id = text(&g, "gatewayId");
                if !self.targets(id)?.is_empty() { return err(409, "ConflictException", format!("Gateway {id} has targets associated with it. Delete all targets before deleting the gateway.")) }
                self.kv.delete(GATEWAY, id)?;
                self.kv.delete(super::TAGS, text(&g, "gatewayArn"))?;
                Ok(reply(202, json!({"gatewayId": id, "status": "DELETING"})))
            }
            ("POST", ["gateways", id, "targets"]) => {
                let g = self.find(id)?;
                let name = input["name"].as_str().filter(|n| good_name(n, 100)).ok_or_else(|| invalid("name must hold up to 100 letters and numbers, with single hyphens between them"))?;
                check_target(&input)?;
                let _one = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(old) = self.targets(text(&g, "gatewayId"))?.into_iter().find(|t| t["name"] == name) {
                    if set(&input["clientToken"]) && old["ClientToken"] == input["clientToken"] { return Ok(reply(202, public(old))) }
                    return err(409, "ConflictException", format!("A target with name '{name}' already exists"));
                }
                let now = iso(now_ms());
                let mut t = json!({"gatewayArn": g["gatewayArn"], "targetId": uuid::Uuid::new_v4().simple().to_string()[..10].to_uppercase(), "createdAt": now, "updatedAt": now, "status": "CREATING", "protocolType": if set(&input["targetConfiguration"]["http"]) { "HTTP" } else { "MCP" }, "Gateway": g["gatewayId"], "ClientToken": input["clientToken"]});
                for k in PARTS { t[k] = input[k].clone() }
                if !t["credentialProviderConfigurations"].is_array() { t["credentialProviderConfigurations"] = json!([]) }
                self.save(&t)?;
                self.prepare(t.clone());
                Ok(reply(202, public(t)))
            }
            ("GET", ["gateways", id, "targets"]) => {
                let g = self.find(id)?;
                let all = self.targets(text(&g, "gatewayId"))?.into_iter().map(|t| json!({"targetId": t["targetId"], "name": t["name"], "status": t["status"], "description": t["description"].as_str().unwrap_or(""), "createdAt": t["createdAt"], "updatedAt": t["updatedAt"]})).collect();
                more("items", all, &paging, 100)
            }
            (_, ["gateways", id, "targets", tid]) => {
                let g = self.find(id)?;
                let mut t = self.target(text(&g, "gatewayId"), tid)?;
                match method {
                    "GET" => Ok(reply(200, public(t))),
                    "DELETE" => { self.kv.delete(TARGET, &format!("{}/{tid}", text(&g, "gatewayId")))?; Ok(reply(202, json!({"gatewayArn": g["gatewayArn"], "targetId": tid, "status": "DELETING"}))) }
                    "PUT" => {
                        let name = input["name"].as_str().filter(|n| good_name(n, 100)).ok_or_else(|| invalid("name is required"))?;
                        check_target(&input)?;
                        if self.targets(text(&g, "gatewayId"))?.iter().any(|x| x["name"] == name && x["targetId"] != *tid) { return err(409, "ConflictException", format!("A target with name '{name}' already exists")) }
                        for k in PARTS { t[k] = input[k].clone() }
                        if !t["credentialProviderConfigurations"].is_array() { t["credentialProviderConfigurations"] = json!([]) }
                        (t["status"], t["updatedAt"], t["statusReasons"]) = (json!("UPDATING"), json!(iso(now_ms())), Value::Null);
                        self.save(&t)?;
                        self.prepare(t.clone());
                        Ok(reply(202, public(t)))
                    }
                    _ => Err(AwsError::not_implemented("This AgentCore Gateway operation")),
                }
            }
            ("PUT", ["gateways", id, "synchronizeTargets"]) => {
                let g = self.find(id)?;
                let mut out = vec![];
                for tid in items(&input["targetIdList"]).filter_map(Value::as_str) {
                    let mut t = self.target(text(&g, "gatewayId"), tid)?;
                    if kind_of(&t).0 != "mcpServer" { return Err(invalid("Only MCP server targets can be synchronized")) }
                    (t["status"], t["updatedAt"], t["statusReasons"]) = (json!("SYNCHRONIZING"), json!(iso(now_ms())), Value::Null);
                    self.save(&t)?;
                    self.prepare(t.clone());
                    out.push(public(t));
                }
                Ok(reply(202, json!({"targets": out})))
            }
            _ => Err(AwsError::not_implemented(format!("AgentCore {method} /{}", s.join("/")))),
        }
    }

    /// Works out a target's tools in the background, then marks it ready or failed.
    fn prepare(self: &Arc<Self>, t: Value) {
        let me = self.clone();
        tokio::spawn(async move {
            let made = me.tools_of(&t, None).await;
            let Ok(mut now) = me.target(text(&t, "Gateway"), text(&t, "targetId")) else { return };
            // It may have been changed again in the meantime.
            if now["updatedAt"] != t["updatedAt"] || now["status"] != t["status"] { return }
            match made {
                Ok(tools) => {
                    (now["Tools"], now["status"]) = (json!(tools), json!("READY"));
                    if kind_of(&t).0 == "mcpServer" { now["lastSynchronizedAt"] = json!(iso(now_ms())) }
                }
                Err(e) => {
                    now["status"] = json!(match text(&t, "status") { "UPDATING" => "UPDATE_UNSUCCESSFUL", "SYNCHRONIZING" => "SYNCHRONIZE_UNSUCCESSFUL", _ => "FAILED" });
                    now["statusReasons"] = json!([e.message]);
                }
            }
            let _ = me.save(&now);
        });
    }

    async fn schema_text(&self, source: &Value, t: &Value) -> Tried<Value> {
        if set(&source["inlinePayload"]) { return Ok(source["inlinePayload"].clone()) }
        let uri = text(&source["s3"], "uri");
        let (bucket, key) = uri.strip_prefix("s3://").and_then(|u| u.split_once('/')).ok_or_else(|| inner("The schema needs an inlinePayload or an s3.uri such as s3://bucket/key"))?;
        let arn: Vec<&str> = text(t, "gatewayArn").split(':').collect();
        let path = format!("/{bucket}/{}", key.split('/').map(url_encode).collect::<Vec<_>>().join("/"));
        let r = self.own.request("s3", arn[3], arn[4], "GET", &path, &[], "").await?;
        if r.status != 200 { return Err(inner(format!("The schema {uri} could not be read (status {})", r.status))) }
        Ok(json!(String::from_utf8_lossy(&r.body)))
    }

    /// The tools of a target: what MCP clients see, and under `How` what a call needs.
    async fn tools_of(&self, t: &Value, c: Option<&Caller>) -> Tried<Vec<Value>> {
        let (kind, conf) = kind_of(t);
        let mut tools = match kind {
            "lambda" => {
                let v = self.schema_text(&conf["toolSchema"], t).await?;
                let v = if let Some(s) = v.as_str() { serde_json::from_str(s).map_err(|e| inner(format!("The tool schema is not valid JSON: {e}")))? } else { v };
                let list = v.as_array().cloned().ok_or_else(|| inner("The tool schema must be a list of tools"))?;
                for x in &list { if text(x, "name").is_empty() || !x["description"].is_string() || x["inputSchema"]["type"] != "object" { return Err(inner("Every tool needs a name, a description, and an inputSchema of type object")) } }
                list
            }
            "openApiSchema" => {
                let v = self.schema_text(conf, t).await?;
                openapi::tools(v.as_str().unwrap_or("")).map_err(inner)?
            }
            "apiGateway" => self.rest_tools(conf)?,
            "mcpServer" => {
                let given = &conf["mcpToolSchema"];
                if set(given) {
                    let v = self.schema_text(given, t).await?;
                    let v: Value = serde_json::from_str(v.as_str().unwrap_or("")).map_err(|e| inner(format!("The tool schema is not valid JSON: {e}")))?;
                    v.as_array().or(v["tools"].as_array()).cloned().ok_or_else(|| inner("The tool schema must hold a list of tools"))?
                } else if c.is_none() && conf["listingMode"] == "DYNAMIC" { vec![] } else {
                    let scope = scope_of(t);
                    let proof = self.proof(t, c, &scope).await?;
                    let (mut all, mut cursor) = (vec![], Value::Null);
                    let mut line = self.connect(t, conf, proof, c).await?;
                    for _ in 0..50 {
                        let r = line.ask("tools/list", if cursor.is_null() { json!({}) } else { json!({"cursor": cursor}) }).await?.0;
                        all.extend(items(&r["tools"]).cloned());
                        cursor = r["nextCursor"].clone();
                        if cursor.is_null() { break }
                    }
                    line.close().await;
                    all
                }
            }
            _ => vec![],
        };
        let mut names = std::collections::HashSet::new();
        for x in &mut tools {
            let own = text(x, "name").to_string();
            if !names.insert(own.clone()) { return Err(inner(format!("There are two tools named {own}"))) }
            x["Own"] = json!(own);
            x["name"] = json!(format!("{}___{own}", text(t, "name")));
        }
        Ok(tools)
    }

    /// Tools from the methods of a REST API that was deployed to a stage here.
    fn rest_tools(&self, conf: &Value) -> Tried<Vec<Value>> {
        let (id, stage) = (text(conf, "restApiId"), text(conf, "stage"));
        let api = self.kv.get("api", id)?.filter(|a| a["type"] == "REST").ok_or_else(|| inner(format!("There is no REST API with the ID {id}")))?;
        let now = &api["deployments"][text(&api["stages"][stage], "deploymentId")]["frozen"];
        if now.is_null() { return Err(inner(format!("The REST API {id} has no stage {stage}"))) }
        let conf = &conf["apiGatewayToolConfiguration"];
        let mut out = vec![];
        for r in now["resources"].as_object().into_iter().flatten().map(|x| x.1) {
            let path = text(r, "path");
            for (method, m) in r["resourceMethods"].as_object().into_iter().flatten() {
                let wanted = items(&conf["toolFilters"]).any(|f| { let p = text(f, "filterPath"); (p == path || p.strip_suffix('*').is_some_and(|b| path.starts_with(b))) && items(&f["methods"]).any(|x| x == method) });
                if !wanted { continue }
                let over = items(&conf["toolOverrides"]).find(|o| o["path"] == path && o["method"] == method.as_str());
                let name = over.and_then(|o| o["name"].as_str()).or(m["operationName"].as_str()).ok_or_else(|| inner(format!("{method} {path} has no operationName, so it needs a name in toolOverrides")))?;
                let (mut props, mut need, mut place) = (Map::new(), vec![], Map::new());
                for p in path.split('/').filter_map(|p| p.strip_prefix('{')?.strip_suffix('}')) { let p = p.trim_end_matches('+'); props.insert(p.into(), json!({"type": "string"})); need.push(json!(p)); place.insert(p.into(), json!("path")); }
                for (k, must) in m["requestParameters"].as_object().into_iter().flatten() {
                    for (start, at) in [("method.request.querystring.", "query"), ("method.request.header.", "header")] { if let Some(k) = k.strip_prefix(start) { props.insert(k.into(), json!({"type": "string"})); if *must == true { need.push(json!(k)) } place.insert(k.into(), json!(at)); } }
                }
                if let Some(model) = m["requestModels"]["application/json"].as_str() {
                    let s: Value = now["models"][model]["schema"].as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
                    for (k, v) in s["properties"].as_object().into_iter().flatten() { props.insert(k.clone(), v.clone()); place.insert(k.clone(), json!("body")); }
                    need.extend(items(&s["required"]).cloned());
                }
                let about = over.and_then(|o| o["description"].as_str()).map_or_else(|| format!("{method} {path}"), String::from);
                out.push(json!({"name": name, "description": about, "inputSchema": {"type": "object", "properties": props, "required": need}, "How": {"method": method, "path": path.replace("+}", "}"), "place": place, "server": format!("/_api/{id}/{stage}")}}));
            }
        }
        if out.is_empty() { return Err(inner("The filters match no method of the API")) }
        Ok(out)
    }

    // ---- credentials for targets ----

    async fn proof(&self, t: &Value, c: Option<&Caller>, scope: &Scope) -> Tried<Proof> {
        let mut out = Proof::default();
        let Some(p) = t["credentialProviderConfigurations"].get(0) else { return Ok(out) };
        let gateway = text(t, "Gateway");
        match text(p, "credentialProviderType") {
            "API_KEY" => {
                let k = &p["credentialProvider"]["apiKeyCredentialProvider"];
                let key = self.identity.api_key(text(k, "providerArn"), scope)?;
                let value = match k["credentialPrefix"].as_str().filter(|p| !p.is_empty()) { Some(p) => format!("{} {key}", p.trim_end()), None => key };
                let rest = kind_of(t).0 == "apiGateway";
                let name = k["credentialParameterName"].as_str().unwrap_or(if rest { "x-api-key" } else { "Authorization" }).to_string();
                if k["credentialLocation"] == "QUERY_PARAMETER" { out.query.push((name, value)) } else { out.headers.push((name, value)) }
            }
            "OAUTH" => {
                let o = &p["credentialProvider"]["oauthCredentialProvider"];
                let input = json!({"scopes": o["scopes"], "customParameters": o["customParameters"]});
                let provider = text(o, "providerArn");
                let token = match o["grantType"].as_str().unwrap_or("CLIENT_CREDENTIALS") {
                    "CLIENT_CREDENTIALS" => self.identity.own_token(provider, gateway, &input, scope).await?,
                    "TOKEN_EXCHANGE" => self.identity.exchanged(provider, c.and_then(|c| c.token.as_deref()).ok_or_else(|| inner("Exchanging a token needs a caller with a token of their own"))?, &input, scope).await?,
                    _ => {
                        let c = c.filter(|c| c.token.is_some()).ok_or_else(|| inner("This target needs a signed-in user, so its tools must be given in mcpToolSchema and callers need a token"))?;
                        let mut ask = input;
                        (ask["oauth2Flow"], ask["resourceCredentialProviderName"], ask["resourceOauth2ReturnUrl"]) = (json!("USER_FEDERATION"), json!(provider), o["defaultReturnUrl"].clone());
                        ask["workloadIdentityToken"] = json!(self.identity.token_for(gateway, Some(&super::identity::person_of(&c.claims)), c.token.as_deref()));
                        let r = self.identity.resource_token(ask, scope).await?;
                        match r["accessToken"].as_str() {
                            Some(t) => t.to_string(),
                            // The MCP way of asking a person to open a page.
                            None => return Err(Oops { code: -32042, message: "This request requires more information.".into(), data: json!({"elicitations": [{"mode": "url", "elicitationId": r["sessionUri"], "url": r["authorizationUrl"], "message": "Please sign in at this address."}]}) }),
                        }
                    }
                };
                out.headers.push(("Authorization".into(), format!("Bearer {token}")));
            }
            "JWT_PASSTHROUGH" => out.headers.push(("Authorization".into(), format!("Bearer {}", c.and_then(|c| c.token.as_deref()).ok_or_else(|| inner("The caller has no token to pass on"))?))),
            "GATEWAY_IAM_ROLE" => {
                let i = &p["credentialProvider"]["iamCredentialProvider"];
                let service = i["service"].as_str().unwrap_or("bedrock-agentcore");
                let region = i["region"].as_str().unwrap_or(&scope.region);
                out.headers.push(("Authorization".into(), format!("AWS4-HMAC-SHA256 Credential={}/20260101/{region}/{service}/aws4_request, SignedHeaders=host, Signature=local", scope.account())));
            }
            _ => {}
        }
        Ok(out)
    }

    /// Addresses of AgentCore on AWS mean this emulator. Nothing here may reach a real account.
    fn local(&self, url: &str) -> std::result::Result<reqwest::Url, String> {
        let u = reach(url, self.in_container)?;
        let host = u.host_str().unwrap_or("");
        if !host.ends_with(".amazonaws.com") { return Ok(u) }
        if !host.starts_with("bedrock-agentcore.") { return Err(format!("{host} is on AWS; use the address of the local copy instead")) }
        reqwest::Url::parse(&format!("{}{}{}", self.inside, u.path(), u.query().map_or(String::new(), |q| format!("?{q}")))).map_err(|e| e.to_string())
    }

    // ---- calling tools ----

    async fn call(&self, g: &Value, t: &Value, tool: &Value, args: &Value, id: &Value, c: &Caller) -> Tried<Answer> {
        let (kind, conf) = kind_of(t);
        let scope = scope_of(t);
        let plain = |ok: bool, s: String| Answer { result: json!({"isError": !ok, "content": [{"type": "text", "text": s}]}), headers: vec![] };
        match kind {
            "lambda" => {
                let mut custom = json!({"bedrockAgentCoreMessageVersion": "1.0", "bedrockAgentCoreAwsRequestId": c.request_id, "bedrockAgentCoreMcpMessageId": id.as_str().map_or(id.to_string(), String::from), "bedrockAgentCoreGatewayId": g["gatewayId"], "bedrockAgentCoreTargetId": t["targetId"], "bedrockAgentCoreToolName": tool["name"]});
                let map = |l: Vec<(String, String)>| l.into_iter().map(|(k, v)| (k, json!(v))).collect::<Map<_, _>>();
                let (h, q) = (map(c.kept(t)), map(c.kept_query(t)));
                if !h.is_empty() { custom["bedrockAgentCorePropagatedHeaders"] = h.into() }
                if !q.is_empty() { custom["bedrockAgentCorePropagatedQueryParameters"] = q.into() }
                let r = self.lambda.invoke(text(conf, "lambdaArn"), args.to_string().into(), Options { context: Some(json!({"custom": custom}).to_string()), ..Default::default() }).await?;
                let failed = r.error.is_some();
                Ok(plain(!failed, String::from_utf8_lossy(&r.bytes().await).into_owned()))
            }
            "openApiSchema" | "apiGateway" => {
                let how = &tool["How"];
                let proof = self.proof(t, Some(c), &scope).await?;
                let (mut path, mut query, mut headers, mut body) = (text(how, "path").to_string(), proof.query, proof.headers, Map::new());
                for (k, v) in args.as_object().into_iter().flatten().filter(|x| set(x.1)) {
                    let s = v.as_str().map_or(v.to_string(), String::from);
                    match how["place"][k].as_str() {
                        Some("path") => path = path.replace(&format!("{{{k}}}"), &url_part(&s)),
                        Some("query") if v.is_array() => query.extend(items(v).map(|x| (k.clone(), x.as_str().map_or(x.to_string(), String::from)))),
                        Some("query") => query.push((k.clone(), s)),
                        Some("header") => headers.push((k.clone(), s)),
                        Some(_) => { body.insert(k.clone(), v.clone()); }
                        None => {}
                    }
                }
                if path.contains('{') { return Err(refused(-32602, format!("A value for the path {path} is missing"))) }
                headers.extend(c.kept(t));
                query.extend(c.kept_query(t));
                let server = text(how, "server");
                let mut u = if server.starts_with('/') { reqwest::Url::parse(&format!("{}{server}{path}", self.inside)).map_err(|e| e.to_string())? } else { self.local(&format!("{}{path}", server.trim_end_matches('/')))? };
                if !query.is_empty() { u.query_pairs_mut().extend_pairs(query); }
                let mut r = self.http.request(text(how, "method").parse().map_err(|_| inner("unknown HTTP method"))?, u.clone()).header("accept", "application/json");
                for (k, v) in &headers { r = r.header(k, v) }
                let whole = body.remove("body").filter(|_| how["whole"] == true);
                if let Some(w) = whole { r = r.json(&w) } else if !body.is_empty() || how["body"] == true { r = r.json(&body) }
                let r = r.send().await.map_err(|e| inner(format!("{u} did not answer: {e}")))?;
                let status = r.status();
                let back = kept_back(t, r.headers());
                let said = r.text().await.map_err(|e| inner(e.to_string()))?;
                let mut a = plain(status.is_success(), if status.is_success() || !said.is_empty() { said } else { format!("The API answered with status {status}") });
                a.headers = back;
                Ok(a)
            }
            "mcpServer" => {
                let proof = self.proof(t, Some(c), &scope).await?;
                let mut line = self.connect(t, conf, proof, Some(c)).await?;
                let r = line.ask("tools/call", json!({"name": tool["Own"], "arguments": args})).await;
                line.close().await;
                r.map(|(result, h)| Answer { result, headers: kept_back(t, &h) })
            }
            _ => Err(refused(-32602, "This target has no tools")),
        }
    }

    async fn connect(&self, t: &Value, conf: &Value, proof: Proof, c: Option<&Caller>) -> Tried<Line> {
        let mut url = self.local(text(conf, "endpoint"))?;
        let mut query = proof.query;
        let mut headers = proof.headers;
        if let Some(c) = c { query.extend(c.kept_query(t)); headers.extend(c.kept(t)) }
        if !query.is_empty() { url.query_pairs_mut().extend_pairs(query); }
        // A runtime here starts one container for each session, so all calls for a gateway share one.
        if url.path().starts_with("/runtimes/") { headers.push(("X-Amzn-Bedrock-AgentCore-Runtime-Session-Id".into(), format!("gateway-{}-{}-0000000000", text(t, "Gateway"), text(t, "targetId")))) }
        let mut l = Line { http: self.http.clone(), url, headers, session: None, version: VERSIONS[2].into(), n: 0 };
        let r = l.ask("initialize", json!({"protocolVersion": l.version, "capabilities": {}, "clientInfo": {"name": "agentcore-gateway", "version": "1.0"}})).await?.0;
        if let Some(v) = r["protocolVersion"].as_str() { l.version = v.into() }
        l.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await?;
        Ok(l)
    }

    async fn all_tools(&self, g: &Value, c: &Caller) -> Tried<Vec<(Value, Value)>> {
        let mut out = vec![];
        let strict = g["protocolConfiguration"]["mcp"]["listingFailureMode"] != "SKIP_FAILED";
        for mut t in self.targets(text(g, "gatewayId"))? {
            let tools = if kind_of(&t).1["listingMode"] == "DYNAMIC" && !set(&kind_of(&t).1["mcpToolSchema"]) && t["status"] == "READY" {
                match self.tools_of(&t, Some(c)).await { Ok(l) => l, Err(e) if strict => return Err(e), Err(_) => vec![] }
            } else { t["Tools"].as_array().cloned().unwrap_or_default() };
            t.as_object_mut().unwrap().shift_remove("Tools");
            out.extend(tools.into_iter().map(|x| (t.clone(), x)));
        }
        Ok(out)
    }

    async fn answer(&self, g: &Value, m: &Value, c: &Caller, extra: &mut Vec<(String, String)>) -> Tried<Value> {
        let mcp = &g["protocolConfiguration"]["mcp"];
        let speaks: Vec<&str> = VERSIONS.into_iter().filter(|v| mcp["supportedVersions"].as_array().is_none_or(|l| l.is_empty() || l.iter().any(|x| x == v))).collect();
        let p = &m["params"];
        let info = json!({"name": g["name"], "version": "1.0.0"});
        match text(m, "method") {
            "initialize" => {
                let asked = text(p, "protocolVersion");
                // The newest version has no initialize, so it is never the answer here.
                let version = speaks.iter().find(|v| **v == asked && asked != VERSIONS[3]).or(speaks.iter().rev().find(|v| **v != VERSIONS[3])).ok_or_else(|| refused(-32602, "Unsupported protocol version"))?;
                if set(&mcp["sessionConfiguration"]) {
                    let id = uuid::Uuid::new_v4().to_string();
                    self.sessions.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), now_ms());
                    extra.push(("Mcp-Session-Id".into(), id));
                }
                let mut r = json!({"protocolVersion": version, "capabilities": {"tools": {"listChanged": false}}, "serverInfo": info});
                if set(&mcp["instructions"]) { r["instructions"] = mcp["instructions"].clone() }
                Ok(r)
            }
            "server/discover" if speaks.contains(&VERSIONS[3]) => {
                let mut r = json!({"supportedVersions": speaks, "capabilities": {"tools": {"listChanged": false}}, "serverInfo": info});
                if set(&mcp["instructions"]) { r["instructions"] = mcp["instructions"].clone() }
                Ok(r)
            }
            "ping" => Ok(json!({})),
            "tools/list" => {
                let mut all: Vec<Value> = vec![];
                if mcp["searchType"] == "SEMANTIC" { all.push(json!({"name": SEARCH, "description": "A special tool that returns a trimmed down list of tools given a context. Use this tool only when there are many tools available and you want to get a subset that matches the provided context.", "inputSchema": {"type": "object", "properties": {"query": {"type": "string", "description": "The context to search for"}}, "required": ["query"]}})) }
                all.extend(self.all_tools(g, c).await?.into_iter().map(|x| public_tool(x.1)));
                if mcp["disableMcpListToolsPagination"] == true { return Ok(json!({"tools": all})) }
                let from = match p["cursor"].as_str() { Some(s) => B64.decode(s).ok().and_then(|b| String::from_utf8(b).ok()?.parse::<usize>().ok()).ok_or_else(|| refused(-32602, "Invalid cursor"))?, None => 0 };
                let mut r = json!({"tools": all.iter().skip(from).take(PAGE).collect::<Vec<_>>()});
                if all.len() > from + PAGE { r["nextCursor"] = json!(B64.encode((from + PAGE).to_string())) }
                Ok(r)
            }
            "tools/call" => {
                let (name, args) = (text(p, "name"), if p["arguments"].is_object() { p["arguments"].clone() } else { json!({}) });
                let all = self.all_tools(g, c).await?;
                let (began, done) = (Instant::now(), |target: &Value, r: &Tried<Answer>| {
                    let id = c.request_id.as_str();
                    let error = match r { Err(e) => json!(e.message), Ok(a) if a.result["isError"] == true => json!(text(&a.result["content"][0], "text").chars().take(300).collect::<String>()), _ => Value::Null };
                    self.recent.add(id, json!({"gateway": g["gatewayId"], "target": target, "tool": name, "at": iso(now_ms()), "arguments": args, "error": error}));
                });
                if name == SEARCH && mcp["searchType"] == "SEMANTIC" {
                    let query = args["query"].as_str().ok_or_else(|| refused(-32602, "query is required"))?;
                    let words: Vec<String> = all.iter().map(|(_, t)| format!("{} {} {}", text(t, "Own"), text(t, "description"), t["inputSchema"]["properties"].as_object().map_or(String::new(), |o| o.iter().map(|(k, v)| format!("{k} {} ", text(v, "description"))).collect()))).collect();
                    let score = self.model.alike(query, &words).await;
                    let mut order: Vec<usize> = (0..all.len()).filter(|i| score[*i] > 0.0).collect();
                    order.sort_by(|a, b| score[*b].total_cmp(&score[*a]));
                    let tools: Vec<Value> = order.into_iter().take(10).map(|i| public_tool(all[i].1.clone())).collect();
                    let r = json!({"tools": tools});
                    done(&Value::Null, &Ok(Answer { result: Value::Null, headers: vec![] }));
                    return Ok(json!({"isError": false, "content": [{"type": "text", "text": r.to_string()}], "structuredContent": r}));
                }
                let (t, tool) = all.iter().find(|x| x.1["name"] == name).ok_or_else(|| refused(-32602, format!("Unknown tool: {name}")))?;
                let lacking: Vec<&str> = items(&tool["inputSchema"]["required"]).filter_map(Value::as_str).filter(|k| args[*k].is_null()).collect();
                if !lacking.is_empty() { return Err(refused(-32602, format!("Parameter validation failed: missing {}", lacking.join(", ")))) }
                let r = self.call(g, t, tool, &args, &m["id"], c).await;
                done(&t["name"], &r);
                println!("gateway {} called {name} in {}ms", text(g, "gatewayId"), began.elapsed().as_millis());
                let a = r?;
                extra.extend(a.headers);
                Ok(a.result)
            }
            other => Err(refused(-32601, format!("Method not found: {other}"))),
        }
    }

    // ---- the gateway's own address ----

    pub async fn serve(self: &Arc<Self>, id: &str, path: &str, domain: &str, req: Request<Body>) -> Response<Body> {
        let say = |status: u16, v: Value| reply(status, v);
        let Ok(g) = self.find(id) else { return say(404, json!({"message": "Gateway not found"})) };
        if req.method() == Method::OPTIONS { return Response::new(Body::empty()) }
        // Behind its own host name the path has no prefix.
        let by_name = domain.starts_with(&format!("{id}.gateway."));
        let root = if by_name { format!("http://{domain}") } else { format!("http://{domain}/_gateway/{id}") };
        if path.starts_with("/.well-known/oauth-protected-resource") {
            let a = &g["authorizerConfiguration"]["customJWTAuthorizer"];
            let Some((issuer, _)) = text(a, "discoveryUrl").split_once("/.well-known/") else { return say(404, json!({"message": "This gateway takes no tokens"})) };
            let mut v = json!({"authorization_servers": [issuer], "resource": format!("{root}/mcp"), "bearer_methods_supported": ["header"]});
            if set(&a["allowedScopes"]) { v["scopes_supported"] = a["allowedScopes"].clone() }
            return say(200, v);
        }
        let (parts, body) = req.into_parts();
        let stop = |status: u16, code: i64, m: &str| say(status, json!({"jsonrpc": "2.0", "id": null, "error": {"code": code, "message": m}}));
        let mut c = Caller { query: parse_form(parts.uri.query().unwrap_or("")).unwrap_or_default(), headers: parts.headers, token: None, claims: Value::Null, request_id: uuid::Uuid::new_v4().to_string(), scope: scope_of(&g) };
        match text(&g, "authorizerType") {
            "CUSTOM_JWT" => match auth::allowed(&self.http, self.in_container, &g["authorizerConfiguration"], &c.headers).await {
                Ok((token, claims)) => (c.token, c.claims) = (Some(token), claims),
                Err((status, why)) => {
                    println!("gateway {id} refused a caller: {why}");
                    let mut r = stop(status, -32001, if status == 403 { "Insufficient scope" } else if c.headers.contains_key("authorization") { "Invalid Bearer token" } else { "Missing Bearer token" });
                    r.headers_mut().insert("www-authenticate", HeaderValue::from_str(&format!("Bearer resource_metadata=\"{root}/.well-known/oauth-protected-resource\"{}", if status == 403 { ", error=\"insufficient_scope\"" } else { "" })).unwrap());
                    return r;
                }
            },
            "AWS_IAM" if !c.headers.get("authorization").is_some_and(|a| a.as_bytes().starts_with(b"AWS4-")) => return stop(403, -32002, "Authorization error - the request is not signed with AWS credentials"),
            _ => {}
        }
        let Ok(raw) = to_bytes(body, 10 << 20).await else { return stop(413, -32600, "The request is too large") };
        if let Some((name, "invocations")) = path.trim_matches('/').split_once('/') { return self.pass_on(&g, name, c, parts.method, raw).await }
        if path.trim_end_matches('/') != "/mcp" { return say(404, json!({"message": "Not found"})) }
        if parts.method == Method::DELETE && let Some(s) = c.headers.get("mcp-session-id").and_then(|v| v.to_str().ok()) {
            self.sessions.lock().unwrap_or_else(|e| e.into_inner()).remove(s);
            return Response::new(Body::empty());
        }
        if parts.method != Method::POST { return stop(405, -32600, "Only POST is supported") }
        let mut m: Value = match serde_json::from_slice(&raw) { Ok(v) => v, Err(_) => return stop(400, -32700, "Parse error") };
        if !m.is_object() || m["jsonrpc"] != "2.0" { return stop(400, -32600, "Invalid request") }

        let life = g["protocolConfiguration"]["mcp"]["sessionConfiguration"]["sessionTimeoutInSeconds"].as_i64().unwrap_or(3600) * 1000;
        if set(&g["protocolConfiguration"]["mcp"]["sessionConfiguration"]) && m["method"] != "initialize" && let Some(s) = c.headers.get("mcp-session-id").and_then(|v| v.to_str().ok()) {
            let mut all = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            all.retain(|_, at| now_ms() - *at < life);
            match all.get_mut(s) { Some(at) => *at = now_ms(), None => return stop(404, -32001, "Session not found") }
        }

        // ---- the user's own function may change or answer the request ----
        let hook = |point: &str| items(&g["interceptorConfigurations"]).find(|i| items(&i["interceptionPoints"]).any(|p| p == point)).cloned();
        let shown = |i: &Value, h: &HeaderMap| if i["inputConfiguration"]["passRequestHeaders"] == true { h.iter().filter_map(|(k, v)| Some((k.to_string(), json!(v.to_str().ok()?)))).collect::<Map<_, _>>().into() } else { Value::Null };
        let view = |i: &Value, h: &HeaderMap, body: &Value| { let mut v = json!({"path": "/mcp", "httpMethod": "POST", "body": body}); let h = shown(i, h); if set(&h) { v["headers"] = h } v };
        let original = m.clone();
        let mut early = None;
        if let Some(i) = hook("REQUEST") {
            let event = json!({"interceptorInputVersion": "1.0", "mcp": {"rawGatewayRequest": {"body": String::from_utf8_lossy(&raw)}, "gatewayRequest": view(&i, &c.headers, &m)}});
            match self.intercept(&i, event).await {
                Ok(v) => {
                    let now = &v["mcp"]["transformedGatewayRequest"];
                    if set(&now["body"]) { m = now["body"].clone() }
                    for (k, v) in now["headers"].as_object().into_iter().flatten() { if let (Ok(k), Ok(v)) = (k.parse::<axum::http::HeaderName>(), HeaderValue::from_str(v.as_str().unwrap_or(""))) { c.headers.insert(k, v); } }
                    if set(&v["mcp"]["transformedGatewayResponse"]) { early = Some(v["mcp"]["transformedGatewayResponse"].clone()) }
                }
                Err(e) => return self.explain(&g, &m["id"], e),
            }
        }
        let mut extra = vec![];
        let (mut status, mut out) = match early {
            Some(r) => {
                extra.extend(r["headers"].as_object().into_iter().flatten().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))));
                (r["statusCode"].as_u64().unwrap_or(200) as u16, r["body"].clone())
            }
            // Notices such as "initialized" get no answer.
            None if m["id"].is_null() => (202, Value::Null),
            None => match self.answer(&g, &m, &c, &mut extra).await {
                Ok(mut r) => {
                    let newest = c.headers.get("mcp-protocol-version").is_some_and(|v| v == VERSIONS[3]) || p_version(&m) == VERSIONS[3];
                    if newest {
                        r["resultType"] = json!("complete");
                        if m["method"] != "tools/call" { (r["cacheScope"], r["ttlMs"]) = (json!("private"), json!(0)) }
                    }
                    (200, json!({"jsonrpc": "2.0", "id": m["id"], "result": r}))
                }
                Err(e) => (200, self.fault(&g, &m["id"], e)),
            },
        };
        if let Some(i) = hook("RESPONSE").filter(|_| status != 202) {
            let mut there = json!({"statusCode": status, "headers": extra.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<Map<_, _>>(), "body": out});
            if items(&i["inputConfiguration"]["payloadFilter"]["exclude"]).any(|e| e["field"] == "RESPONSE_BODY") { there.as_object_mut().unwrap().shift_remove("body"); }
            let event = json!({"interceptorInputVersion": "1.0", "mcp": {"rawGatewayRequest": {"body": original.to_string()}, "gatewayRequest": view(&i, &c.headers, &m), "gatewayResponse": there}});
            match self.intercept(&i, event).await {
                Ok(v) => {
                    let r = &v["mcp"]["transformedGatewayResponse"];
                    if set(&r["body"]) { out = r["body"].clone() }
                    if let Some(s) = r["statusCode"].as_u64() { status = s as u16 }
                    for (k, v) in r["headers"].as_object().into_iter().flatten() { if let Some(v) = v.as_str() { extra.retain(|e| !e.0.eq_ignore_ascii_case(k)); extra.push((k.clone(), v.into())) } }
                }
                Err(e) => return self.explain(&g, &m["id"], e),
            }
        }
        let stream = g["protocolConfiguration"]["mcp"]["streamingConfiguration"]["enableResponseStreaming"] == true && c.headers.get("accept").is_some_and(|a| a.to_str().is_ok_and(|a| a.contains("text/event-stream")));
        let mut r = if out.is_null() { Response::builder().status(status).body(Body::empty()).unwrap() } else if stream && m["method"] == "tools/call" { Response::builder().status(status).header("content-type", "text/event-stream").body(Body::from(format!("event: message\ndata: {out}\n\n"))).unwrap() } else { say(status, out) };
        for (k, v) in extra { if let (Ok(k), Ok(v)) = (k.parse::<axum::http::HeaderName>(), HeaderValue::from_str(&v)) && !["content-length", "content-type", "transfer-encoding"].contains(&k.as_str()) { r.headers_mut().insert(k, v); } }
        r
    }

    fn fault(&self, g: &Value, id: &Value, e: Oops) -> Value {
        println!("gateway {}: {}", text(g, "gatewayId"), e.message);
        let hide = e.code == -32603 && g["exceptionLevel"] != "DEBUG";
        let mut v = json!({"code": e.code, "message": if hide { "An internal error occurred. Please retry later.".to_string() } else { e.message }});
        if set(&e.data) { v["data"] = e.data }
        json!({"jsonrpc": "2.0", "id": id, "error": v})
    }
    fn explain(&self, g: &Value, id: &Value, e: Oops) -> Response<Body> {
        reply(200, self.fault(g, id, e))
    }

    async fn intercept(&self, i: &Value, event: Value) -> Tried<Value> {
        let r = self.lambda.invoke(text(&i["interceptor"]["lambda"], "arn"), event.to_string().into(), Options::default()).await.map_err(|e| inner(format!("The interceptor could not run: {}", e.message)))?;
        let failed = r.error.is_some();
        let v: Value = serde_json::from_slice(&r.bytes().await).unwrap_or_default();
        if failed || v["interceptorOutputVersion"] != "1.0" { return Err(inner(format!("The interceptor gave no usable answer: {v}"))) }
        Ok(v)
    }

    /// Hands a whole request to an agent behind the gateway, and its answer back as it comes.
    async fn pass_on(&self, g: &Value, name: &str, c: Caller, method: Method, body: bytes::Bytes) -> Response<Body> {
        let fail = |s: u16, m: &str| reply(s, json!({"message": m}));
        let Some(t) = self.targets(text(g, "gatewayId")).unwrap_or_default().into_iter().find(|t| t["name"] == name && kind_of(t).0 == "agentcoreRuntime") else { return fail(404, "Target not found") };
        if method != Method::POST { return fail(405, "Only POST is supported") }
        if items(&g["interceptorConfigurations"]).next().is_some() { return AwsError::not_implemented("Interceptors for HTTP targets").json_response() }
        let conf = kind_of(&t).1;
        let proof = match self.proof(&t, Some(&c), &c.scope).await { Ok(p) => p, Err(e) => { println!("gateway {}: {}", text(g, "gatewayId"), e.message); return fail(500, if g["exceptionLevel"] == "DEBUG" { &e.message } else { "An internal error occurred. Please retry later." }) } };
        let mut headers: Vec<(String, String)> = c.headers.iter().filter(|(k, _)| matches!(k.as_str(), "content-type" | "accept") || k.as_str().starts_with(super::PREFIX) || k.as_str().starts_with("x-amzn-bedrock-agentcore-runtime")).filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_string()))).collect();
        headers.extend(c.kept(&t));
        headers.extend(proof.headers);
        let path = format!("/runtimes/{}/invocations?qualifier={}", url_part(text(conf, "arn")), url_encode(conf["qualifier"].as_str().unwrap_or("DEFAULT")));
        let pairs: Vec<(&str, String)> = headers.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        match self.own.open("bedrock-agentcore", &c.scope.region, c.scope.account(), "POST", &path, &pairs, body).await {
            Ok(r) => {
                let mut out = Response::builder().status(r.status().as_u16());
                for (k, v) in r.headers() { if matches!(k.as_str(), "content-type" | "mcp-session-id") || k.as_str().starts_with("x-amzn-bedrock-agentcore-runtime") { out = out.header(k, v) } }
                self.recent.add(&c.request_id, json!({"gateway": g["gatewayId"], "target": name, "tool": Value::Null, "at": iso(now_ms()), "error": if r.status().is_success() { Value::Null } else { json!(format!("status {}", r.status())) }}));
                out.body(Body::from_stream(r.bytes_stream())).unwrap()
            }
            Err(e) => fail(502, &e),
        }
    }

    /// Every target with its tools, for the web interface.
    pub fn overview(&self, id: &str) -> Result<Value> {
        let g = self.find(id)?;
        Ok(json!(self.targets(text(&g, "gatewayId"))?.into_iter().map(|t| { let tools: Vec<Value> = items(&t["Tools"]).cloned().map(public_tool).collect(); let kind = kind_of(&t).0.to_string(); let mut t = public(t); (t["tools"], t["kind"]) = (json!(tools), json!(kind)); t }).collect::<Vec<_>>()))
    }
}

fn p_version(m: &Value) -> &str {
    text(&m["params"]["_meta"], "io.modelcontextprotocol/protocolVersion")
}
fn public_tool(t: Value) -> Value {
    public(t)
}
/// A resource's own region and account, read from its ARN.
fn scope_of(v: &Value) -> Scope {
    let p: Vec<&str> = text(v, "gatewayArn").split(':').collect();
    Scope::new("", p.get(3).unwrap_or(&"us-east-1"), "bedrock-agentcore").with_account(p.get(4).unwrap_or(&"000000000000"))
}
fn kept_back(t: &Value, h: &HeaderMap) -> Vec<(String, String)> {
    items(&t["metadataConfiguration"]["allowedResponseHeaders"]).filter_map(|k| { let k = k.as_str()?; Some((k.to_string(), h.get(k.to_ascii_lowercase().as_str())?.to_str().ok()?.to_string())) }).collect()
}

/// A conversation with another MCP server.
struct Line {
    http: reqwest::Client,
    url: reqwest::Url,
    headers: Vec<(String, String)>,
    session: Option<String>,
    version: String,
    n: u64,
}

impl Line {
    fn dress(&self, mut r: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        for (k, v) in &self.headers { r = r.header(k, v) }
        if let Some(s) = &self.session { r = r.header("mcp-session-id", s) }
        r.header("mcp-protocol-version", &self.version)
    }
    async fn send(&mut self, m: Value) -> Tried<reqwest::Response> {
        let r = self.dress(self.http.post(self.url.clone())).header("accept", "application/json, text/event-stream").json(&m).send().await.map_err(|e| inner(format!("The MCP server at {} did not answer: {e}", self.url)))?;
        if let Some(s) = r.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) { self.session = Some(s.into()) }
        if r.status().is_success() { return Ok(r) }
        let status = r.status();
        let said: String = r.text().await.unwrap_or_default().chars().take(300).collect();
        Err(inner(format!("The MCP server at {} answered with status {status}: {said}", self.url)))
    }
    async fn ask(&mut self, method: &str, params: Value) -> Tried<(Value, HeaderMap)> {
        self.n += 1;
        let id = self.n;
        let mut r = self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await?;
        let headers = r.headers().clone();
        let stream = headers.get("content-type").is_some_and(|t| t.as_bytes().starts_with(b"text/event-stream"));
        let mut found = None;
        let mut held: Vec<u8> = vec![];
        while let Some(b) = r.chunk().await.map_err(|e| inner(e.to_string()))? {
            held.extend_from_slice(&b);
            // The answer may come while the server keeps the stream open.
            if stream && let Some(v) = event_with(&held, id) { found = Some(v); break }
        }
        let v = found.or_else(|| if stream { event_with(&[&held[..], b"\n\n"].concat(), id) } else { serde_json::from_slice(&held).ok() }).ok_or_else(|| inner(format!("The MCP server at {} gave no answer to {method}", self.url)))?;
        if set(&v["error"]) { return Err(Oops { code: v["error"]["code"].as_i64().unwrap_or(-32603), message: text(&v["error"], "message").into(), data: v["error"]["data"].clone() }) }
        Ok((v["result"].clone(), headers))
    }
    async fn close(self) {
        if self.session.is_some() { let _ = self.dress(self.http.delete(self.url.clone())).timeout(Duration::from_secs(5)).send().await; }
    }
}
/// The finished event that answers request `id`, if it has arrived.
fn event_with(held: &[u8], id: u64) -> Option<Value> {
    let s = String::from_utf8_lossy(held).replace("\r\n", "\n");
    let whole = &s[..s.rfind("\n\n")?];
    whole.split("\n\n").find_map(|e| {
        let data: Vec<&str> = e.lines().filter_map(|l| l.strip_prefix("data:")).map(|l| l.strip_prefix(' ').unwrap_or(l)).collect();
        serde_json::from_str::<Value>(&data.join("\n")).ok().filter(|v| v["id"] == id && (set(&v["result"]) || set(&v["error"])))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn events_and_names() {
        assert_eq!(event_with(b"data: {\"method\":\"x\"}\n\nevent: message\ndata: {\"id\":2,\"result\":{}}\n\n", 2), Some(json!({"id": 2, "result": {}})));
        assert_eq!(event_with(b"data: {\"id\":2,\"result\":{}}\n", 2), None);
        assert!(good_name("My-tool1", 48) && !good_name("a--b", 48) && !good_name("a_b", 48) && !good_name("", 48));
    }
}
