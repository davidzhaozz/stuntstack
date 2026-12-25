//! The web interface and the few endpoints that are its own rather than AWS's.
use crate::App;
use crate::model::{Model, Settings};
use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, Response},
};
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(RustEmbed)]
#[folder = "web/dist"]
#[allow_missing = true]
struct Files;

#[derive(Deserialize)]
struct Probe {
    ollama_url: String,
    #[serde(default)]
    model: String,
}

fn reply(status: u16, v: Value) -> Response<Body> {
    Response::builder().status(status).header("content-type", "application/json").body(Body::from(v.to_string())).unwrap()
}

fn file(path: &str) -> Response<Body> {
    // Page addresses such as /_console/s3/my-bucket are handled in the browser.
    let name = if path.starts_with("assets/") { path } else { "index.html" };
    let Some(f) = Files::get(name) else {
        let hint = "The web interface is not built. Run: npm --prefix web ci && npm --prefix web run build";
        return Response::builder().status(404).body(Body::from(hint)).unwrap();
    };
    let kind = match name.rsplit('.').next() {
        Some("js") => "text/javascript",
        Some("css") => "text/css",
        Some("svg") => "image/svg+xml",
        Some("woff2") => "font/woff2",
        _ => "text/html; charset=utf-8",
    };
    // Asset names contain a hash of their content, so they can be kept forever.
    let cache = if name == "index.html" { "no-cache" } else { "public, max-age=31536000, immutable" };
    Response::builder()
        .header("content-type", kind)
        .header("cache-control", cache)
        .header("x-frame-options", "DENY")
        .body(Body::from(f.data.into_owned()))
        .unwrap()
}

/// Optional servers from compose.yaml: name, port inside Docker, port variable and default, address.
const ADDONS: &[(&str, u16, &str, &str, &str)] = &[
    ("kafka", 9092, "STUNTSTACK_KAFKA_PORT", "19092", "{}"),
    ("opensearch", 9200, "STUNTSTACK_OPENSEARCH_PORT", "19200", "http://{}"),
    ("postgres", 5432, "STUNTSTACK_POSTGRES_PORT", "15432", "postgresql://test:test@{}/app"),
    ("mysql", 3306, "STUNTSTACK_MYSQL_PORT", "13306", "mysql://test:test@{}/app"),
    ("valkey", 6379, "STUNTSTACK_VALKEY_PORT", "16379", "redis://{}"),
    ("rabbitmq", 5672, "STUNTSTACK_RABBITMQ_PORT", "25672", "amqp://test:test@{}"),
];

async fn addons(in_container: bool) -> Value {
    let checks = ADDONS.iter().map(|(name, inside, var, default, address)| async move {
        let port = std::env::var(var).ok().filter(|p| !p.is_empty()).unwrap_or(default.to_string());
        let (outer, inner) = (format!("127.0.0.1:{port}"), format!("{name}:{inside}"));
        let connect = tokio::net::TcpStream::connect(if in_container { &inner } else { &outer });
        let up = tokio::time::timeout(std::time::Duration::from_secs(1), connect).await;
        json!({
            "name": name, "running": matches!(up, Ok(Ok(_))),
            "address": address.replace("{}", &outer), "container_address": address.replace("{}", &inner),
        })
    });
    json!(futures_util::future::join_all(checks).await)
}

/// Applies a change to the saved settings; fields that are left out keep their value.
fn merged(model: &Model, body: &[u8]) -> Result<Settings, String> {
    let change: serde_json::Map<String, Value> = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let mut all = json!(model.settings());
    all.as_object_mut().unwrap().extend(change);
    serde_json::from_value(all).map_err(|e| e.to_string())
}

pub async fn handle(app: &App, req: Request<Body>) -> Response<Body> {
    let (model, agents) = (&app.model, &app.agents);
    let path = req.uri().path().trim_start_matches("/_console").trim_start_matches('/').to_string();
    let Some(api) = path.strip_prefix("api/") else { return file(&path) };
    let method = req.method().clone();
    let body = to_bytes(req.into_body(), 1 << 20).await.unwrap_or_default();
    let bad = |e: String| reply(400, json!({"error": e}));
    match (method, api) {
        (Method::GET, "calls") => reply(200, app.calls.list()),
        (Method::GET, "model/calls") => reply(200, json!(model.calls())),
        (Method::GET, "agentcore/sessions") => reply(200, agents.session_list()),
        (Method::POST, "agentcore/logs") => {
            let v: Value = serde_json::from_slice(&body).unwrap_or_default();
            match agents.session_logs(v["runtime"].as_str().unwrap_or(""), v["session"].as_str().unwrap_or("")).await {
                Ok(logs) => reply(200, json!({"logs": logs})),
                Err(e) => bad(e),
            }
        }
        (Method::GET, "agentcore/calls") => reply(200, agents.gateway.recent.list()),
        (Method::GET, "agentcore/grants") => match agents.identity.grants() {
            Ok(v) => reply(200, v),
            Err(e) => bad(e.message),
        },
        (Method::POST, "agentcore/memory" | "agentcore/gateway" | "agentcore/revoke") => {
            let v: Value = serde_json::from_slice(&body).unwrap_or_default();
            let id = v["id"].as_str().unwrap_or("");
            let r = match api { "agentcore/memory" => agents.memory.overview(id), "agentcore/gateway" => agents.gateway.overview(id), _ => agents.identity.revoke(id).map(|_| json!({})) };
            match r {
                Ok(v) => reply(200, v),
                Err(e) => bad(e.message),
            }
        }
        (Method::POST, "ecs/output") => {
            let v: Value = serde_json::from_slice(&body).unwrap_or_default();
            match app.ecs.output(v["task"].as_str().unwrap_or(""), v["container"].as_str().unwrap_or("")).await {
                Ok(o) => reply(200, o),
                Err(e) => bad(e),
            }
        }
        (Method::POST, "states/executions" | "states/execution") => {
            let v: Value = serde_json::from_slice(&body).unwrap_or_default();
            let r = if path.ends_with('s') { app.sfn.overview(v["machine"].as_str().unwrap_or("")) } else { app.sfn.detail(v["execution"].as_str().unwrap_or("")) };
            match r {
                Ok(v) => reply(200, v),
                Err(e) => bad(e.message),
            }
        }
        (Method::GET, "elb") => match app.elb.overview() {
            Ok(v) => reply(200, v),
            Err(e) => bad(e.message),
        },
        (Method::GET, "lambda/status") => reply(200, app.lambda.status()),
        (Method::GET, "apigateway/recent") => reply(200, app.api.recent.list()),
        (Method::GET, "sns/recent") => reply(200, app.sns.recent.list()),
        (Method::GET, "events/recent") => reply(200, app.events.recent.list()),
        (Method::POST, "sqs/messages") => {
            let v: Value = serde_json::from_slice(&body).unwrap_or_default();
            match app.sqs.peek(v["arn"].as_str().unwrap_or("")) {
                Ok(m) => reply(200, m),
                Err(e) => bad(e.message),
            }
        }
        (Method::GET, "addons") => reply(200, addons(model.in_container).await),
        (Method::GET, "model") => reply(200, json!(model.settings())),
        (Method::PUT, "model") => match merged(model, &body) {
            Ok(s) => match model.save(s) {
                Ok(()) => reply(200, json!(model.settings())),
                Err(e) => bad(e),
            },
            Err(e) => bad(e),
        },
        (Method::POST, "model/check" | "model/test") => match serde_json::from_slice::<Probe>(&body) {
            Ok(p) if api == "model/check" => reply(200, model.check(&p.ollama_url).await),
            Ok(p) => reply(200, model.test(&p.ollama_url, &p.model).await),
            Err(e) => bad(e.to_string()),
        },
        _ => reply(404, json!({"error": "not found"})),
    }
}
