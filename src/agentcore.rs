//! Bedrock AgentCore Runtime: runs your agent's container, one per session.
mod auth;
mod gateway;
pub mod identity;
mod memory;
mod openapi;

use crate::{
    Scope,
    containers::Containers,
    error::{AwsError, Result, err},
    kv::Kv,
    util::{iso, now_ms, url_decode},
};
use axum::{body::{Body, to_bytes}, http::{HeaderMap, HeaderValue, Method, Request, Response}};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, atomic::{AtomicI64, AtomicUsize, Ordering::SeqCst}},
    time::Duration,
};

const SESSION: &str = "x-amzn-bedrock-agentcore-runtime-session-id";
const PREFIX: &str = "x-amzn-bedrock-agentcore-runtime-";
const KIND: &str = "agentcore-runtime";
const TAGS: &str = "agentcore-tags";
const MAX_PAYLOAD: usize = 100 << 20;
/// AWS gives an agent two minutes to become ready.
const START_LIMIT: Duration = Duration::from_secs(120);

/// Settings that would change behaviour. Accepting them silently would mislead.
const UNSUPPORTED: &[&str] = &[
    "capacityProviderConfiguration", "filesystemConfigurations", "hooksConfiguration", "allowedPorts",
];

struct Running {
    container: String,
    base: String,
}

struct Session {
    runtime: String,
    name: String,
    version: u64,
    id: String,
    started: i64,
    idle_limit: i64,
    life_limit: i64,
    last_used: AtomicI64,
    in_use: AtomicUsize,
    running: tokio::sync::Mutex<Option<Running>>,
}

/// Counts a request as in progress until its reply has been fully sent.
struct InUse(Arc<Session>);
impl Drop for InUse {
    fn drop(&mut self) {
        self.0.last_used.store(now_ms(), SeqCst);
        self.0.in_use.fetch_sub(1, SeqCst);
    }
}

type Key = (String, u64, String);

pub struct AgentCore {
    kv: Arc<Kv>,
    containers: Arc<Containers>,
    http: reqwest::Client,
    sessions: Mutex<HashMap<Key, Arc<Session>>>,
    pub memory: Arc<memory::Memory>,
    pub gateway: Arc<gateway::Gateway>,
    pub identity: Arc<identity::Identity>,
}

/// The other services that AgentCore builds on.
pub struct Uses {
    pub kv: Arc<Kv>,
    pub containers: Arc<Containers>,
    pub own: Arc<crate::own::Own>,
    pub model: Arc<crate::model::Model>,
    pub sns: Arc<crate::sns::Sns>,
    pub lambda: Arc<crate::lambda::Lambda>,
    pub secrets: Arc<crate::secrets::Secrets>,
    pub base: String,
}

fn invalid(m: impl Into<String>) -> AwsError {
    AwsError::new(400, "ValidationException", m)
}
fn missing(what: &str) -> AwsError {
    AwsError::new(404, "ResourceNotFoundException", format!("{what} was not found"))
}
fn agent_error(m: impl Into<String>) -> AwsError {
    AwsError::new(424, "RuntimeClientError", m)
}
fn reply(status: u16, v: Value) -> Response<Body> {
    Response::builder().status(status).header("content-type", "application/json").body(Body::from(v.to_string())).unwrap()
}
fn valid_name(n: &str) -> bool {
    n.len() <= 48 && n.starts_with(|c: char| c.is_ascii_alphabetic()) && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

struct Protocol {
    port: u64,
    path: String,
    mcp: bool,
}

fn protocol(config: &Value) -> Protocol {
    let p = &config["protocolConfiguration"];
    let (port, path) = match p["serverProtocol"].as_str() {
        Some("MCP") => (8000, "/mcp"),
        Some("A2A") => (9000, "/"),
        _ => (8080, "/invocations"),
    };
    Protocol { port: p["port"].as_u64().unwrap_or(port), path: p["path"].as_str().unwrap_or(path).into(), mcp: p["serverProtocol"] == "MCP" }
}

fn check_config(c: &Value) -> Result<()> {
    if let Some(k) = UNSUPPORTED.iter().find(|k| !c[**k].is_null()) {
        return Err(AwsError::not_implemented(format!("The AgentCore Runtime setting {k}")));
    }
    if !c["authorizerConfiguration"].is_null() {
        auth::check(&c["authorizerConfiguration"])?;
    }
    if !c["agentRuntimeArtifact"]["codeConfiguration"].is_null() {
        return Err(AwsError::not_implemented("Deploying AgentCore code from S3 instead of a container image"));
    }
    let image = c["agentRuntimeArtifact"]["containerConfiguration"]["containerUri"].as_str().unwrap_or("");
    if image.is_empty() || !image.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-/:@".contains(&b)) || image.contains("..") {
        return Err(invalid("agentRuntimeArtifact.containerConfiguration.containerUri must be a container image name"));
    }
    for (k, max) in [("idleRuntimeSessionTimeout", 28_800), ("maxLifetime", 28_800)] {
        let v = &c["lifecycleConfiguration"][k];
        if !v.is_null() && !v.as_u64().is_some_and(|n| (60..=max).contains(&n)) {
            return Err(invalid(format!("lifecycleConfiguration.{k} must be between 60 and {max} seconds")));
        }
    }
    Ok(())
}

impl AgentCore {
    pub fn new(u: Uses) -> Result<Arc<AgentCore>> {
        let http = reqwest::Client::builder().no_proxy().connect_timeout(Duration::from_secs(5)).build()
            .map_err(|e| AwsError::new(500, "InternalServerException", e.to_string()))?;
        let identity = identity::Identity::new(u.kv.clone(), u.secrets, u.containers.in_container, &u.base);
        let memory = memory::Memory::new(u.kv.clone(), u.own.clone(), u.model.clone(), u.sns);
        let gateway = gateway::Gateway::new(u.kv.clone(), u.own, u.lambda, u.model, identity.clone(), &u.containers, &u.base);
        Ok(Arc::new(AgentCore { kv: u.kv, containers: u.containers, http, sessions: Mutex::default(), memory, gateway, identity }))
    }

    fn sessions(&self) -> MutexGuard<'_, HashMap<Key, Arc<Session>>> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Finishes interrupted work, then ends sessions that are idle or too old.
    pub async fn watch(self: Arc<Self>) {
        tokio::spawn(self.memory.clone().watch());
        self.gateway.resume();
        for r in self.kv.list(KIND).unwrap_or_default() {
            if matches!(r["status"].as_str(), Some("CREATING" | "UPDATING")) {
                self.prepare(r["id"].as_str().unwrap_or("").into());
            }
        }
        loop {
            tokio::time::sleep(Duration::from_secs(10)).await;
            let now = now_ms();
            let due: Vec<_> = self.sessions().iter().filter(|(_, s)| {
                now - s.started > s.life_limit || (s.in_use.load(SeqCst) == 0 && now - s.last_used.load(SeqCst) > s.idle_limit)
            }).map(|(k, s)| (k.clone(), s.clone())).collect();
            for (key, s) in due {
                // An agent working in the background says so when pinged, and is left alone.
                if now - s.started <= s.life_limit && self.is_busy(&s).await {
                    s.last_used.store(now_ms(), SeqCst);
                    continue;
                }
                self.end(&key).await;
            }
        }
    }

    async fn is_busy(&self, s: &Session) -> bool {
        let Some(base) = s.running.lock().await.as_ref().map(|r| r.base.clone()) else { return false };
        let ping = self.http.get(format!("{base}/ping")).timeout(Duration::from_secs(2)).send().await;
        match ping {
            Ok(r) => r.json::<Value>().await.is_ok_and(|v| v["status"] == "HealthyBusy"),
            Err(_) => false,
        }
    }

    async fn end(&self, key: &Key) -> bool {
        let Some(s) = self.sessions().remove(key) else { return false };
        if let Some(r) = s.running.lock().await.take() {
            let _ = self.containers.docker.remove(&r.container).await;
        }
        true
    }

    async fn end_where(&self, wanted: impl Fn(&Key) -> bool) {
        let keys: Vec<_> = self.sessions().keys().filter(|k| wanted(k)).cloned().collect();
        for k in keys {
            self.end(&k).await;
        }
    }

    // ---- requests ----

    pub async fn handle(self: &Arc<Self>, req: Request<Body>, query: Vec<(String, String)>, scope: &Scope) -> Response<Body> {
        self.route(req, query, scope).await.unwrap_or_else(|e| e.json_response())
    }

    async fn route(self: &Arc<Self>, req: Request<Body>, query: Vec<(String, String)>, scope: &Scope) -> Result<Response<Body>> {
        let (parts, body) = req.into_parts();
        let q = |n: &str| query.iter().find(|(k, _)| k == n).map(|(_, v)| v.as_str());
        let segments: Vec<String> = parts.uri.path().trim_matches('/').split('/')
            .map(|s| url_decode(s).ok_or_else(|| invalid("The path is not valid"))).collect::<Result<_>>()?;
        let s: Vec<&str> = segments.iter().map(String::as_str).collect();
        let payload = to_bytes(body, MAX_PAYLOAD).await.map_err(|_| invalid("The payload is larger than 100 MB"))?;
        if let (&Method::POST, ["runtimes", arn, "invocations"]) = (&parts.method, s.as_slice()) {
            // In its own task, so a caller that gives up mid-start cannot orphan a container.
            let (me, arn, qualifier) = (self.clone(), arn.to_string(), q("qualifier").map(String::from));
            let task = tokio::spawn(async move { me.invoke(&arn, qualifier.as_deref(), &parts.headers, payload).await });
            return task.await.map_err(|e| AwsError::new(500, "InternalServerException", e.to_string()))?;
        }
        if let (&Method::POST, ["runtimes", arn, "stopruntimesession"]) = (&parts.method, s.as_slice()) {
            let (r, version) = self.resolve(arn, q("qualifier"))?;
            let id = parts.headers.get(SESSION).and_then(|v| v.to_str().ok()).ok_or_else(|| invalid("runtimeSessionId is required"))?;
            if !self.end(&(r["id"].as_str().unwrap().into(), version, id.into())).await {
                return Err(missing("The session"));
            }
            return Ok(Response::builder().header(SESSION, id).header("content-type", "application/json").body(Body::from("{}")).unwrap());
        }
        let input: Value = if payload.is_empty() { json!({}) } else {
            serde_json::from_slice(&payload).map_err(|_| invalid("The request body is not valid JSON"))?
        };
        match (parts.method.as_str(), s.as_slice()) {
            (method, ["memories", ..]) => self.memory.route(method, &s, input, scope).await,
            (method, ["gateways", ..]) => self.gateway.route(method, &s, input, &query, parts.headers.get("host").and_then(|h| h.to_str().ok()), scope).await,
            ("POST", ["identities", op] | ["identities", "oauth2", op]) => self.identity.route(op, input, scope).await,
            ("GET", ["tags", arn]) => Ok(reply(200, json!({"tags": self.kv.get(TAGS, arn)?.unwrap_or(json!({}))}))),
            ("POST", ["tags", arn]) => tag(&self.kv, arn, &input["tags"]).map(|_| reply(204, json!({}))),
            ("DELETE", ["tags", arn]) => {
                let mut t = self.kv.get(TAGS, arn)?.unwrap_or(json!({}));
                t.as_object_mut().unwrap().retain(|k, _| !query.iter().any(|(n, v)| n == "tagKeys" && v == k));
                self.kv.put(TAGS, arn, &t)?;
                Ok(reply(204, json!({})))
            }
            ("PUT", ["runtimes"]) => self.create(input, scope),
            ("POST", ["runtimes"]) => {
                let prefix = arn_prefix(scope);
                let all = self.kv.list(KIND)?;
                page("agentRuntimes", all.iter().filter(|r| r["arn"].as_str().unwrap_or("").starts_with(&prefix)).map(|r| listing(r, latest(r))).collect(), &query)
            }
            ("GET", ["runtimes", id]) => {
                let r = self.find(id)?;
                let v = match q("version") {
                    Some(v) => v.parse().map_err(|_| invalid("version must be a number"))?,
                    None => latest(&r),
                };
                let config = r["versions"][v.to_string()].as_object().ok_or_else(|| missing("That version of the agent runtime"))?;
                let mut out = summary(&r, v);
                out.as_object_mut().unwrap().extend(config.clone());
                Ok(reply(200, out))
            }
            ("PUT", ["runtimes", id]) => self.update(id, input),
            ("DELETE", ["runtimes", id]) => {
                if q("version").is_some() {
                    return Err(AwsError::not_implemented("Deleting one version of an agent runtime"));
                }
                let r = self.find(id)?;
                self.kv.delete(KIND, id)?;
                self.kv.delete(TAGS, r["arn"].as_str().unwrap_or(""))?;
                self.end_where(|k| k.0 == *id).await;
                Ok(reply(202, json!({"status": "DELETING", "agentRuntimeId": r["id"]})))
            }
            ("POST", ["runtimes", id, "versions"]) => {
                let r = self.find(id)?;
                page("agentRuntimes", (1..=latest(&r)).rev().map(|v| listing(&r, v)).collect(), &query)
            }
            ("PUT", ["runtimes", id, "runtime-endpoints"]) => {
                let mut r = self.find(id)?;
                let name = input["name"].as_str().filter(|n| valid_name(n)).ok_or_else(|| invalid("name must start with a letter and contain only letters, numbers and underscores"))?;
                if !r["endpoints"][name].is_null() {
                    return err(409, "ConflictException", format!("An endpoint named {name} already exists"));
                }
                let version = wanted_version(&r, &input)?;
                let now = iso(now_ms());
                r["endpoints"][name] = json!({"version": version, "description": input["description"], "createdAt": now, "lastUpdatedAt": now});
                self.kv.put(KIND, id, &r)?;
                Ok(reply(202, endpoint(&r, name)))
            }
            ("POST", ["runtimes", id, "runtime-endpoints"]) => {
                let r = self.find(id)?;
                page("runtimeEndpoints", r["endpoints"].as_object().unwrap().keys().map(|n| endpoint(&r, n)).collect(), &query)
            }
            (method, ["runtimes", id, "runtime-endpoints", name]) => {
                let mut r = self.find(id)?;
                if r["endpoints"][*name].is_null() {
                    return Err(missing("The endpoint"));
                }
                match method {
                    "GET" => Ok(reply(200, endpoint(&r, name))),
                    _ if *name == "DEFAULT" => err(409, "ConflictException", "The DEFAULT endpoint always follows the latest version and cannot be changed"),
                    "PUT" => {
                        r["endpoints"][*name]["version"] = json!(wanted_version(&r, &input)?);
                        r["endpoints"][*name]["lastUpdatedAt"] = json!(iso(now_ms()));
                        if !input["description"].is_null() {
                            r["endpoints"][*name]["description"] = input["description"].clone();
                        }
                        self.kv.put(KIND, id, &r)?;
                        Ok(reply(202, endpoint(&r, name)))
                    }
                    "DELETE" => {
                        r["endpoints"].as_object_mut().unwrap().remove(*name);
                        self.kv.put(KIND, id, &r)?;
                        Ok(reply(202, json!({"status": "DELETING", "agentRuntimeId": id, "endpointName": name})))
                    }
                    _ => Err(AwsError::not_implemented("This AgentCore operation")),
                }
            }
            _ => Err(AwsError::not_implemented(format!("AgentCore {} {}", parts.method, parts.uri.path()))),
        }
    }

    fn find(&self, id: &str) -> Result<Value> {
        self.kv.get(KIND, id)?.ok_or_else(|| missing("The agent runtime"))
    }

    fn create(self: &Arc<Self>, input: Value, scope: &Scope) -> Result<Response<Body>> {
        let name = input["agentRuntimeName"].as_str().filter(|n| valid_name(n))
            .ok_or_else(|| invalid("agentRuntimeName must start with a letter and contain only letters, numbers and underscores, up to 48"))?;
        check_config(&input)?;
        let tags = input["tags"].clone();
        let prefix = arn_prefix(scope);
        if self.kv.list(KIND)?.iter().any(|r| r["name"] == name && r["arn"].as_str().unwrap_or("").starts_with(&prefix)) {
            return err(409, "ConflictException", format!("An agent runtime named {name} already exists"));
        }
        let id = format!("{name}-{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let now = iso(now_ms());
        let r = json!({
            "id": id, "name": name, "arn": format!("{prefix}{id}"), "createdAt": now, "lastUpdatedAt": now, "status": "CREATING",
            "versions": {"1": config_of(input)}, "endpoints": {"DEFAULT": {"createdAt": now, "lastUpdatedAt": now}}
        });
        self.kv.put(KIND, &id, &r)?;
        tag(&self.kv, r["arn"].as_str().unwrap_or(""), &tags)?;
        self.prepare(id);
        Ok(reply(202, summary(&r, 1)))
    }

    fn update(self: &Arc<Self>, id: &str, input: Value) -> Result<Response<Body>> {
        check_config(&input)?;
        let mut r = self.find(id)?;
        let v = latest(&r) + 1;
        r["versions"][v.to_string()] = config_of(input);
        r["status"] = json!("UPDATING");
        r["lastUpdatedAt"] = json!(iso(now_ms()));
        self.kv.put(KIND, id, &r)?;
        self.prepare(id.into());
        Ok(reply(202, summary(&r, v)))
    }

    /// Fetches the image in the background, then marks the runtime ready or failed.
    fn prepare(self: &Arc<Self>, id: String) {
        let me = self.clone();
        tokio::spawn(async move {
            let Ok(r) = me.find(&id) else { return };
            let version = latest(&r);
            let image = image_of(&r["versions"][version.to_string()]);
            let result = me.containers.docker.ensure_image(&image).await;
            // Look again: it may have been deleted or updated in the meantime.
            let Ok(mut r) = me.find(&id) else { return };
            if latest(&r) != version {
                return;
            }
            match result {
                Ok(()) => {
                    r["status"] = json!("READY");
                    r.as_object_mut().unwrap().remove("failureReason");
                }
                Err(e) => {
                    r["status"] = json!(if version == 1 { "CREATE_FAILED" } else { "UPDATE_FAILED" });
                    r["failureReason"] = json!(e);
                }
            }
            let _ = me.kv.put(KIND, &id, &r);
        });
    }

    // ---- running agents ----

    fn resolve(&self, arn: &str, qualifier: Option<&str>) -> Result<(Value, u64)> {
        let r = self.find(arn.rsplit('/').next().unwrap_or(arn))?;
        let name = qualifier.filter(|q| !q.is_empty()).unwrap_or("DEFAULT");
        let e = r["endpoints"].get(name).ok_or_else(|| missing(&format!("The endpoint {name}")))?;
        let version = e["version"].as_u64().unwrap_or(latest(&r));
        Ok((r, version))
    }

    async fn invoke(&self, arn: &str, qualifier: Option<&str>, headers: &HeaderMap, payload: bytes::Bytes) -> Result<Response<Body>> {
        let (r, version) = self.resolve(arn, qualifier)?;
        match r["status"].as_str() {
            Some("READY") => {}
            Some("CREATE_FAILED" | "UPDATE_FAILED") => return Err(invalid(format!("The agent runtime is not usable: {}", r["failureReason"].as_str().unwrap_or("")))),
            s => return err(409, "ConflictException", format!("The agent runtime is not ready yet; its status is {}", s.unwrap_or("unknown"))),
        }
        let config = &r["versions"][version.to_string()];
        let session_id = match headers.get(SESSION) {
            Some(v) => v.to_str().ok().filter(|s| (33..=256).contains(&s.len())).ok_or_else(|| invalid("runtimeSessionId must be between 33 and 256 characters"))?.to_string(),
            None => uuid::Uuid::new_v4().to_string(),
        };
        // An agent takes either tokens or AWS credentials, never both.
        let bearer = headers.get("authorization").is_some_and(|a| a.as_bytes().to_ascii_lowercase().starts_with(b"bearer "));
        let caller = if config["authorizerConfiguration"].is_null() {
            if bearer {
                return err(403, "AccessDeniedException", "Authorization method mismatch. The agent is configured for a different authorization method than what was used in your request.");
            }
            None
        } else {
            match auth::allowed(&self.http, self.containers.in_container, &config["authorizerConfiguration"], headers).await {
                Ok(c) => Some(c),
                Err((_, why)) if bearer => return err(401, "UnauthorizedException", format!("The token was refused: {why}")),
                Err(_) => return err(403, "AccessDeniedException", "Authorization method mismatch. The agent is configured for a different authorization method than what was used in your request."),
            }
        };
        let user = headers.get("x-amzn-bedrock-agentcore-runtime-user-id").and_then(|v| v.to_str().ok()).map(|u| format!("id:{u}"));
        let person = caller.as_ref().map(|c| identity::person_of(&c.1)).or(user);
        let pass = self.identity.token_for(r["id"].as_str().unwrap_or(""), person.as_deref(), caller.as_ref().map(|c| c.0.as_str()));
        let (session, guard) = self.session(&r, version, &session_id, config);
        let p = protocol(config);
        let base = {
            // Holding this lock makes simultaneous first calls share one container.
            let mut running = session.running.lock().await;
            if let Some(old) = running.as_ref()
                && !self.containers.docker.inspect(&old.container).await.is_ok_and(|c| c["State"]["Running"] == true)
            {
                let old = running.take().unwrap();
                let _ = self.containers.docker.remove(&old.container).await;
            }
            if running.is_none() {
                match self.start(&session, config, &p).await {
                    Ok(started) => *running = Some(started),
                    Err(e) => {
                        drop(running);
                        self.sessions().remove(&(session.runtime.clone(), version, session_id));
                        return Err(e);
                    }
                }
            }
            running.as_ref().unwrap().base.clone()
        };

        let mut req = self.http.post(format!("{base}{}", p.path)).timeout(Duration::from_secs(3600)).header(SESSION, &session_id).header("WorkloadAccessToken", pass);
        let allowed: Vec<String> = config["requestHeaderConfiguration"]["requestHeaderAllowlist"].as_array().into_iter().flatten()
            .filter_map(|h| h.as_str().map(str::to_ascii_lowercase)).collect();
        for (k, v) in headers {
            let name = k.as_str();
            let known = matches!(name, "content-type" | "accept" | "mcp-session-id" | "mcp-protocol-version" | "mcp-method" | "mcp-name" | "x-amzn-trace-id" | "traceparent" | "tracestate" | "baggage" | "oauth2callbackurl")
                || (name.starts_with(PREFIX) && name != SESSION)
                // The emulator's own signature is never passed on, as on AWS.
                || (allowed.iter().any(|a| a == name) && !v.as_bytes().starts_with(b"AWS4-"));
            if known {
                req = req.header(k, v);
            }
        }
        let res = match req.body(payload).send().await {
            Ok(r) => r,
            Err(e) if e.is_timeout() => return Err(agent_error("The agent did not answer in time")),
            Err(e) => {
                // A crashing container counts as running for a moment longer. Waiting for its end
                // makes sure the next call gets a new one.
                let id = session.running.lock().await.as_ref().map(|r| r.container.clone());
                for _ in 0..20 {
                    let Some(id) = &id else { break };
                    if !self.containers.docker.inspect(id).await.is_ok_and(|c| c["State"]["Running"] == true) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                return Err(agent_error(format!("The connection to the agent failed: {e}")));
            }
        };
        let status = res.status().as_u16();
        // MCP uses status codes as part of its protocol, so those pass through.
        if status >= 400 && !p.mcp {
            let text = res.text().await.unwrap_or_default();
            let text: String = text.chars().take(500).collect();
            return Err(agent_error(format!("Received error ({status}) from runtime: {text}")));
        }
        let mut out = Response::builder().status(status).header(SESSION, &session_id);
        for (k, v) in res.headers() {
            if matches!(k.as_str(), "content-type" | "mcp-session-id" | "mcp-protocol-version") {
                out = out.header(k, v);
            }
        }
        let stream = res.bytes_stream().map(move |b| {
            let _still_in_use = &guard;
            b
        });
        let mut out = out.body(Body::from_stream(stream)).unwrap();
        out.headers_mut().entry("content-type").or_insert(HeaderValue::from_static("application/octet-stream"));
        Ok(out)
    }

    fn session(&self, r: &Value, version: u64, id: &str, config: &Value) -> (Arc<Session>, InUse) {
        let runtime = r["id"].as_str().unwrap().to_string();
        let limit = |k: &str, default: i64| config["lifecycleConfiguration"][k].as_i64().unwrap_or(default) * 1000;
        let mut all = self.sessions();
        let s = all.entry((runtime.clone(), version, id.into())).or_insert_with(|| Arc::new(Session {
            runtime, name: r["name"].as_str().unwrap_or("").into(), version, id: id.into(), started: now_ms(),
            idle_limit: limit("idleRuntimeSessionTimeout", 900), life_limit: limit("maxLifetime", 28_800),
            last_used: AtomicI64::new(now_ms()), in_use: AtomicUsize::new(0), running: Default::default(),
        })).clone();
        // Counted while the list is locked, so cleanup cannot end the session in between.
        s.in_use.fetch_add(1, SeqCst);
        (s.clone(), InUse(s))
    }

    async fn start(&self, s: &Session, config: &Value, p: &Protocol) -> Result<Running> {
        let broken = |e: String| AwsError::new(500, "InternalServerException", e);
        let image = image_of(config);
        self.containers.docker.ensure_image(&image).await.map_err(agent_error)?;
        let mut env = std::collections::BTreeMap::from([
            ("AWS_REGION".to_string(), "us-east-1".to_string()),
            ("AWS_DEFAULT_REGION".into(), "us-east-1".into()),
            ("AWS_ACCESS_KEY_ID".into(), "test".into()),
            ("AWS_SECRET_ACCESS_KEY".into(), "test".into()),
            ("DOCKER_CONTAINER".into(), "1".into()),
        ]);
        let exposed = format!("{}/tcp", p.port);
        let link = self.containers.link().await.map_err(broken)?;
        let (network, mut host) = (link.network.clone(), link.settings.clone());
        if network.is_none() {
            host["PortBindings"] = json!({&exposed: [{"HostIp": "127.0.0.1", "HostPort": ""}]});
        }
        let here = format!("http://{}:{}", link.host, self.containers.port);
        // Older versions of AWS's Python package for agents ignore the first. In newer ones, the few
        // functions that only work with AWS itself stop with an error instead of contacting it.
        for k in ["AWS_ENDPOINT_URL", "BEDROCK_AGENTCORE_DP_ENDPOINT", "BEDROCK_AGENTCORE_CP_ENDPOINT"] {
            env.insert(k.into(), here.clone());
        }
        for (k, v) in config["environmentVariables"].as_object().into_iter().flatten() {
            env.insert(k.clone(), link.local(v.as_str().unwrap_or("")));
        }
        let container = self.containers.docker.create(json!({
            "Image": image, "Env": env.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>(),
            "Labels": self.containers.labels("agent", &s.name), "ExposedPorts": {&exposed: {}}, "HostConfig": host
        })).await.map_err(agent_error)?;

        let ready = async {
            self.containers.docker.start(&container).await?;
            // Docker can take a moment to report the address of a container it just started.
            let mut tries = 0;
            let base = loop {
                let info = self.containers.docker.inspect(&container).await?;
                let nets = &info["NetworkSettings"];
                let found = match &network {
                    Some(name) => nets["Networks"][name.as_str()]["IPAddress"].as_str().filter(|ip| !ip.is_empty()).map(|ip| format!("http://{ip}:{}", p.port)),
                    None => nets["Ports"][exposed.as_str()][0]["HostPort"].as_str().map(|port| format!("http://127.0.0.1:{port}")),
                };
                if let Some(base) = found {
                    break base;
                }
                if info["State"]["Running"] != true {
                    return Err("The agent stopped as soon as it started".to_string());
                }
                tries += 1;
                if tries > 100 {
                    return Err("Docker did not give the agent an address".into());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
            let begun = std::time::Instant::now();
            loop {
                let ping = self.http.get(format!("{base}/ping")).timeout(Duration::from_secs(2)).send().await;
                // MCP and A2A servers need not have /ping, so any answer will do.
                if ping.is_ok_and(|r| r.status().is_success() || p.port != 8080) {
                    return Ok(base);
                }
                if self.containers.docker.inspect(&container).await?["State"]["Running"] != true {
                    return Err("The agent stopped before it was ready".to_string());
                }
                if begun.elapsed() > START_LIMIT {
                    return Err(format!("The agent did not answer GET /ping on port {} within {} seconds", p.port, START_LIMIT.as_secs()));
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let result: std::result::Result<String, String> = ready.await;
        match result {
            Ok(base) => Ok(Running { container, base }),
            Err(e) => {
                let logs = self.containers.docker.logs(&container, 20).await.unwrap_or_default();
                let _ = self.containers.docker.remove(&container).await;
                Err(agent_error(if logs.trim().is_empty() { e } else { format!("{e}. Its last output was:\n{}", logs.trim()) }))
            }
        }
    }

    // ---- for the web interface ----

    pub fn session_list(&self) -> Value {
        let mut all: Vec<_> = self.sessions().values().cloned().collect();
        all.sort_by_key(|s| -s.started);
        json!(all.iter().map(|s| json!({
            "runtime": s.runtime, "version": s.version, "id": s.id, "started": iso(s.started),
            "last_used": iso(s.last_used.load(SeqCst)), "busy": s.in_use.load(SeqCst) > 0
        })).collect::<Vec<_>>())
    }

    pub async fn session_logs(&self, runtime: &str, id: &str) -> std::result::Result<String, String> {
        let found = self.sessions().values().find(|s| s.runtime == runtime && s.id == id).cloned();
        let s = found.ok_or("That session has ended")?;
        let container = s.running.lock().await.as_ref().map(|r| r.container.clone()).ok_or("The agent is still starting")?;
        self.containers.docker.logs(&container, 500).await
    }
}

fn arn_prefix(scope: &Scope) -> String {
    format!("arn:aws:bedrock-agentcore:{}:{}:runtime/", scope.region, scope.account())
}
fn image_of(config: &Value) -> String {
    config["agentRuntimeArtifact"]["containerConfiguration"]["containerUri"].as_str().unwrap_or("").into()
}
fn latest(r: &Value) -> u64 {
    r["versions"].as_object().map_or(0, |v| v.len() as u64)
}

fn config_of(mut input: Value) -> Value {
    let c = input.as_object_mut().unwrap();
    for k in ["agentRuntimeName", "agentRuntimeId", "clientToken", "tags"] {
        c.remove(k);
    }
    c.retain(|_, v| !v.is_null());
    let life = &mut input["lifecycleConfiguration"];
    for (k, default) in [("idleRuntimeSessionTimeout", 900), ("maxLifetime", 28_800)] {
        if life[k].is_null() {
            life[k] = json!(default);
        }
    }
    input
}

fn wanted_version(r: &Value, input: &Value) -> Result<u64> {
    match input["agentRuntimeVersion"].as_str() {
        None => Ok(latest(r)),
        Some(v) => v.parse().ok().filter(|v| (1..=latest(r)).contains(v)).ok_or_else(|| missing("That version of the agent runtime")),
    }
}

fn summary(r: &Value, version: u64) -> Value {
    let arn = r["arn"].as_str().unwrap_or("");
    let mut v = json!({
        "agentRuntimeArn": arn, "agentRuntimeId": r["id"], "agentRuntimeName": r["name"], "agentRuntimeVersion": version.to_string(),
        "createdAt": r["createdAt"], "lastUpdatedAt": r["lastUpdatedAt"], "status": r["status"],
        "workloadIdentityDetails": {"workloadIdentityArn": arn.replace(":runtime/", ":workload-identity-directory/default/workload-identity/")}
    });
    if !r["failureReason"].is_null() {
        v["failureReason"] = r["failureReason"].clone();
    }
    v
}

fn listing(r: &Value, version: u64) -> Value {
    let mut v = summary(r, version);
    v.as_object_mut().unwrap().retain(|k, _| !matches!(k.as_str(), "createdAt" | "workloadIdentityDetails" | "failureReason"));
    v["description"] = json!(r["versions"][version.to_string()]["description"].as_str().unwrap_or(""));
    v
}

fn endpoint(r: &Value, name: &str) -> Value {
    let e = &r["endpoints"][name];
    let version = e["version"].as_u64().unwrap_or(latest(r)).to_string();
    let mut v = json!({
        "name": name, "endpointName": name, "id": name, "agentRuntimeId": r["id"], "agentRuntimeArn": r["arn"],
        "agentRuntimeEndpointArn": format!("{}/runtime-endpoint/{name}", r["arn"].as_str().unwrap_or("")),
        "liveVersion": version, "targetVersion": version, "status": "READY", "createdAt": e["createdAt"], "lastUpdatedAt": e["lastUpdatedAt"]
    });
    if let Some(d) = e["description"].as_str() {
        v["description"] = json!(d);
    }
    v
}

fn tag(kv: &Kv, arn: &str, tags: &Value) -> Result<()> {
    let Some(new) = tags.as_object().filter(|t| !t.is_empty()) else { return Ok(()) };
    let mut all = kv.get(TAGS, arn)?.unwrap_or(json!({}));
    all.as_object_mut().unwrap().extend(new.clone());
    kv.put(TAGS, arn, &all)
}

/// Part of a list, where the request says how much and from where.
fn more(name: &str, all: Vec<Value>, input: &Value, usual: usize) -> Result<Response<Body>> {
    let start: usize = match input["nextToken"].as_str() { Some(t) => t.parse().map_err(|_| invalid("nextToken is not valid"))?, None => 0 };
    let max = input["maxResults"].as_u64().map_or(usual, |n| n as usize).clamp(1, 1000);
    let mut out = json!({name: all.iter().skip(start).take(max).collect::<Vec<_>>()});
    if start + max < all.len() {
        out["nextToken"] = json!((start + max).to_string());
    }
    Ok(reply(200, out))
}

fn page(name: &str, items: Vec<Value>, query: &[(String, String)]) -> Result<Response<Body>> {
    let q = |n: &str| query.iter().find(|(k, _)| k == n).and_then(|(_, v)| v.parse::<usize>().ok());
    let (start, max) = (q("nextToken").unwrap_or(0), q("maxResults").unwrap_or(100).clamp(1, 100));
    let mut out = json!({name: items.iter().skip(start).take(max).collect::<Vec<_>>()});
    if start + max < items.len() {
        out["nextToken"] = json!((start + max).to_string());
    }
    Ok(reply(200, out))
}
