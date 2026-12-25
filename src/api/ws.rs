//! WebSocket APIs: connections, routes, and sending messages back to clients.
use super::{Api, auth::{Verdict, function_of}, http::stage_fill, members};
use crate::{httpevent::{problem, proper, request_time}, jsonpath::Path, lambda::Options, util::{iso, now_ms}};
use axum::{body::Body, extract::{FromRequestParts, ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade}}, http::{Method, Request, Response}, response::IntoResponse};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use std::{collections::HashMap, sync::{Arc, Mutex, MutexGuard, atomic::{AtomicI64, Ordering::SeqCst}}, time::Duration};
use tokio::sync::mpsc;

struct Socket {
    api: String,
    send: mpsc::Sender<Message>,
    since: i64,
    active: AtomicI64,
}

#[derive(Default)]
pub struct Sockets(Mutex<HashMap<String, Arc<Socket>>>);

impl Sockets {
    fn all(&self) -> MutexGuard<'_, HashMap<String, Arc<Socket>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn close_api(&self, api: &str) {
        for s in self.all().values().filter(|s| s.api == api) {
            let _ = s.send.try_send(Message::Close(None));
        }
    }
}

impl Api {
    pub(super) async fn socket(self: &Arc<Self>, a: Value, path: &str, domain: &str, req: Request<Body>) -> Response<Body> {
        let mut parts = path.trim_matches('/').splitn(2, '/');
        let (stage, rest) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or(""));
        if rest.starts_with("@connections/") {
            return self.manage_socket(path, req).await;
        }
        if a["stages"][&stage].is_null() || !rest.is_empty() {
            return problem(403, "Forbidden");
        }
        let (mut head, _) = req.into_parts();
        let up = match WebSocketUpgrade::from_request_parts(&mut head, &()).await {
            Ok(u) => u,
            Err(e) => return e.into_response(),
        };
        let id = crate::secrets::pick(&"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_".chars().collect::<Vec<_>>(), 15).unwrap_or_default() + "=";
        let since = now_ms();
        let frozen = Self::frozen(&a, &a["stages"][&stage]);
        let me = self.clone();
        let mut one = Map::new();
        let mut many: Map<String, Value> = Map::new();
        for (k, v) in &head.headers {
            let (k, v) = (proper(k.as_str()), json!(String::from_utf8_lossy(v.as_bytes())));
            many.entry(k.clone()).or_insert(json!([])).as_array_mut().unwrap().push(v.clone());
            one.insert(k, v);
        }
        let query: Map<_, _> = crate::util::parse_form(head.uri.query().unwrap_or("")).unwrap_or_default().into_iter().map(|(k, v)| (k, json!(v))).collect();
        let agent = one.get("User-Agent").cloned().unwrap_or(Value::Null);
        let context = json!({"stage": stage, "connectedAt": since, "identity": {"sourceIp": "127.0.0.1", "userAgent": agent}, "domainName": domain, "connectionId": id, "apiId": a["id"], "messageDirection": "IN", "authorizer": null});
        let mut session = Session { api: me, a, frozen, stage, context, id: id.clone() };

        let mut event = json!({"headers": one, "multiValueHeaders": many});
        if !query.is_empty() {
            event["queryStringParameters"] = json!(query);
        }
        if let Some(route) = session.route("$connect") {
            if route["authorizationType"] == "CUSTOM" {
                let who = session.frozen["authorizers"][route["authorizerId"].as_str().unwrap_or("")].clone();
                let arn = format!("arn:aws:execute-api:{}:{}:{}/{}/$connect", session.a["region"].as_str().unwrap_or(""), session.a["account"].as_str().unwrap_or(""), session.a["id"].as_str().unwrap_or(""), session.stage);
                let lost = who["identitySource"].as_array().into_iter().flatten().filter_map(Value::as_str).any(|s| {
                    let k = s.rsplit('.').next().unwrap_or("");
                    if s.contains("querystring") { !query.contains_key(k) } else { !head.headers.contains_key(k.to_lowercase()) }
                });
                let mut e = event.clone();
                (e["type"], e["methodArn"], e["requestContext"]) = (json!("REQUEST"), json!(arn), session.about("$connect", "CONNECT"));
                match if lost { Verdict::Unauthorized } else { session.api.ask(who["authorizerUri"].as_str().unwrap_or(""), e, &arn, false).await } {
                    Verdict::Yes(v) => session.context["authorizer"] = v,
                    Verdict::Unauthorized => return problem(401, "Unauthorized"),
                    Verdict::Forbidden => return problem(403, "Forbidden"),
                    Verdict::Broken(e) => { println!("api: {e}"); return problem(500, "Internal server error") }
                }
            }
            event["requestContext"] = session.about("$connect", "CONNECT");
            event["isBase64Encoded"] = json!(false);
            // The connection only opens when this route agrees.
            match session.run(&route, event, "").await {
                Ok(v) => {
                    let s = v["statusCode"].as_u64().unwrap_or(200) as u16;
                    if !(200..300).contains(&s) {
                        return problem(s, if s == 401 { "Unauthorized" } else { "Forbidden" });
                    }
                }
                Err(e) => { println!("api: $connect failed: {e}"); return problem(502, "Internal server error") }
            }
        }
        let wanted: Vec<String> = head.headers.get("sec-websocket-protocol").and_then(|v| v.to_str().ok()).unwrap_or("").split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).take(1).collect();
        up.protocols(wanted).max_message_size(128 << 10).on_upgrade(move |s| session.talk(s))
    }

    /// `@connections`: sends to a client, looks at a connection, or closes it.
    pub async fn manage_socket(&self, path: &str, req: Request<Body>) -> Response<Body> {
        let id = path.rsplit("@connections/").next().and_then(crate::util::url_decode).unwrap_or_default();
        let gone = || Response::builder().status(410).header("content-type", "application/json").header("x-amzn-errortype", "GoneException").body(Body::from(json!({"message": "Gone"}).to_string())).unwrap();
        let Some(s) = self.sockets.all().get(&id).cloned() else { return gone() };
        match *req.method() {
            Method::POST => {
                let Ok(b) = axum::body::to_bytes(req.into_body(), 128 << 10).await else {
                    return Response::builder().status(413).header("x-amzn-errortype", "PayloadTooLargeException").body(Body::from(json!({"message": "Payload too large"}).to_string())).unwrap();
                };
                let m = match String::from_utf8(b.to_vec()) { Ok(t) => Message::text(t), Err(_) => Message::binary(b) };
                if s.send.send(m).await.is_err() { return gone() }
                s.active.store(now_ms(), SeqCst);
                Response::new(Body::empty())
            }
            Method::DELETE => {
                let _ = s.send.send(Message::Close(None)).await;
                Response::builder().status(204).body(Body::empty()).unwrap()
            }
            _ => Response::builder().header("content-type", "application/json").body(Body::from(json!({"connectedAt": iso(s.since), "lastActiveAt": iso(s.active.load(SeqCst)), "identity": {"sourceIp": "127.0.0.1", "userAgent": ""}}).to_string())).unwrap(),
        }
    }
}

/// One client's connection.
struct Session {
    api: Arc<Api>,
    a: Value,
    frozen: Value,
    stage: String,
    context: Value,
    id: String,
}

impl Session {
    fn route(&self, key: &str) -> Option<Value> {
        members(&self.frozen["routes"]).find(|(_, r)| r["routeKey"] == key).map(|(_, r)| r.clone())
    }
    fn about(&self, key: &str, kind: &str) -> Value {
        let mut c = self.context.clone();
        let (now, id) = (now_ms(), uuid::Uuid::new_v4().to_string());
        for (k, v) in [("routeKey", json!(key)), ("eventType", json!(kind)), ("extendedRequestId", json!(id)), ("requestId", json!(id)), ("requestTime", json!(request_time(now))), ("requestTimeEpoch", json!(now))] {
            c[k] = v;
        }
        c
    }

    /// Runs a route's integration and returns the function's answer.
    async fn run(&self, route: &Value, event: Value, body: &str) -> Result<Value, String> {
        let i = &self.frozen["integrations"][route["target"].as_str().unwrap_or("").trim_start_matches("integrations/")];
        let variables = &self.a["stages"][&self.stage]["stageVariables"];
        let mut event = event;
        if members(variables).next().is_some() {
            event["stageVariables"] = variables.clone();
        }
        if event["requestContext"]["authorizer"].is_null() {
            event["requestContext"].as_object_mut().unwrap().shift_remove("authorizer");
        }
        let limit = Duration::from_millis(i["timeoutInMillis"].as_u64().unwrap_or(29000));
        match i["integrationType"].as_str().unwrap_or("") {
            "MOCK" => Ok(json!({"statusCode": 200})),
            "AWS_PROXY" => {
                let uri = stage_fill(i["integrationUri"].as_str().unwrap_or(""), variables);
                let f = function_of(&uri).ok_or(format!("{uri} is not a function"))?;
                let done = tokio::time::timeout(limit, self.api.lambda.invoke(f, event.to_string().into(), Options::default())).await.map_err(|_| "it timed out")?.map_err(|e| e.message)?;
                let failed = done.error.is_some();
                let b = done.bytes().await;
                if failed { Err(String::from_utf8_lossy(&b).into()) } else { Ok(serde_json::from_slice(&b).unwrap_or_default()) }
            }
            "HTTP" | "HTTP_PROXY" => {
                let mut h = axum::http::HeaderMap::new();
                h.insert("connectionid", self.id.parse().map_err(|_| "bad connection ID")?);
                h.insert("content-type", "application/json".parse().unwrap());
                let body = if body.is_empty() { event.to_string() } else { body.to_string() };
                let r = self.api.forward(i["integrationMethod"].as_str().unwrap_or("POST"), &stage_fill(i["integrationUri"].as_str().unwrap_or(""), variables), h, body.into(), limit).await.map_err(|e| e.1)?;
                let status = r.status().as_u16();
                let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap_or_default();
                Ok(json!({"statusCode": status, "body": String::from_utf8_lossy(&b)}))
            }
            t => Err(format!("the route has no usable integration {t}")),
        }
    }

    async fn talk(self, socket: WebSocket) {
        let (mut out, mut from) = socket.split();
        let (send, mut queue) = mpsc::channel::<Message>(256);
        self.api.sockets.all().insert(self.id.clone(), Arc::new(Socket { api: self.a["id"].as_str().unwrap_or("").into(), send: send.clone(), since: now_ms(), active: AtomicI64::new(now_ms()) }));
        let writer = tokio::spawn(async move {
            while let Some(m) = queue.recv().await {
                let last = matches!(m, Message::Close(_));
                if out.send(m).await.is_err() || last {
                    break;
                }
            }
            let _ = out.close().await;
        });
        let me = Arc::new(self);
        let (mut code, mut why) = (1006u16, String::new());
        // Connections close after ten quiet minutes, as on AWS.
        loop {
            let m = tokio::select! {
                m = from.next() => m,
                _ = tokio::time::sleep(Duration::from_secs(600)) => { let _ = send.send(Message::Close(Some(CloseFrame { code: 1001, reason: "Going away".into() }))).await; code = 1001; why = "Going away".into(); None }
            };
            match m {
                Some(Ok(Message::Text(t))) => {
                    if let Some(s) = me.api.sockets.all().get(&me.id) { s.active.store(now_ms(), SeqCst); }
                    let (me, send, t) = (me.clone(), send.clone(), t.to_string());
                    // Messages are handled at the same time, so a slow one does not hold up the rest.
                    tokio::spawn(async move { me.message(&t, send).await });
                }
                Some(Ok(Message::Binary(_))) => {
                    let _ = send.send(Message::Close(Some(CloseFrame { code: 1003, reason: "Binary is not supported".into() }))).await;
                }
                Some(Ok(Message::Close(f))) => {
                    (code, why) = f.map_or((1005, String::new()), |f| (f.code, f.reason.to_string()));
                    break;
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => break,
            }
        }
        me.api.sockets.all().remove(&me.id);
        drop(send);
        writer.abort();
        if let Some(route) = me.route("$disconnect") {
            let mut c = me.about("$disconnect", "DISCONNECT");
            (c["disconnectStatusCode"], c["disconnectReason"]) = (json!(code), json!(why));
            if let Err(e) = me.run(&route, json!({"headers": {}, "multiValueHeaders": {}, "requestContext": c, "isBase64Encoded": false}), "").await {
                println!("api: $disconnect failed: {e}");
            }
        }
    }

    async fn message(&self, text: &str, send: mpsc::Sender<Message>) {
        // Usually $request.body.action
        let e = self.a["about"]["routeSelectionExpression"].as_str().unwrap_or("");
        let key = e.strip_prefix("${").and_then(|e| e.strip_suffix('}')).or(e.strip_prefix('$')).and_then(|e| e.strip_prefix("request.body"))
            .and_then(|p| Path::parse(&format!("${p}"))?.get(&serde_json::from_str(text).ok()?)).and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
        let route = self.route(&key).filter(|_| !key.is_empty()).or_else(|| self.route("$default"));
        let shown = route.as_ref().and_then(|r| r["routeKey"].as_str()).unwrap_or("$default").to_string();
        let c = self.about(&shown, "MESSAGE");
        let sorry = |m: &str| Message::text(json!({"message": m, "connectionId": self.id, "requestId": c["requestId"]}).to_string());
        let Some(route) = route else {
            let _ = send.send(sorry("Forbidden")).await;
            return;
        };
        let mut c2 = c.clone();
        c2["messageId"] = c["requestId"].clone();
        match self.run(&route, json!({"requestContext": c2, "body": text, "isBase64Encoded": false}), text).await {
            // The answer only goes back when the route has a response.
            Ok(v) => if route["responses"].as_array().is_some_and(|r| !r.is_empty()) || !route["routeResponseSelectionExpression"].is_null() {
                let b = &v["body"];
                if !b.is_null() {
                    let _ = send.send(Message::text(b.as_str().map_or(b.to_string(), String::from))).await;
                }
            },
            Err(e) => {
                println!("api: the route {shown} failed: {e}");
                let _ = send.send(sorry("Internal server error")).await;
            }
        }
    }
}
