//! A local emulator compatible with AWS APIs.
mod agentcore;
mod awsjson;
mod bedrock;
mod checksum;
mod chunked;
mod console;
mod docker;
mod dynamo;
mod error;
mod events;
mod eventstream;
mod iam;
mod kms;
mod kv;
mod model;
mod pattern;
mod query;
mod recent;
mod s3;
mod schedule;
mod secrets;
mod seed;
mod sns;
mod sqs;
mod ssm;
mod sts;
mod util;
mod xml;

use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderMap, HeaderValue, Method, Request, Response},
};
use error::AwsError;
use std::{net::SocketAddr, path::PathBuf, sync::Arc};

pub struct Config {
    pub data_dir: PathBuf,
    /// Resources to create at startup if they do not exist yet.
    pub seed: Option<PathBuf>,
    pub allow_origins: Vec<String>,
}

struct App {
    config: Config,
    s3: Arc<s3::store::Store>,
    model: Arc<model::Model>,
    agents: Arc<agentcore::AgentCore>,
    sqs: Arc<sqs::Sqs>,
    sns: Arc<sns::Sns>,
    dynamo: Arc<dynamo::Dynamo>,
    events: Arc<events::Events>,
    kv: Arc<kv::Kv>,
    kms: Arc<kms::Kms>,
    secrets: Arc<secrets::Secrets>,
    ssm: Arc<ssm::Ssm>,
    iam: Arc<iam::Iam>,
}

/// What the request's SigV4 credential scope says about it.
#[derive(Debug, PartialEq)]
pub(crate) struct Scope {
    pub access_key: String,
    pub region: String,
    pub service: String,
    account: String,
}

impl Scope {
    pub fn new(access_key: &str, region: &str, service: &str) -> Scope {
        // A 12-digit access key picks the account, and so does one made by IAM or STS here.
        let digits = access_key.len() == 12 && access_key.bytes().all(|b| b.is_ascii_digit());
        let account = if digits { access_key.to_string() } else { sts::account_of(access_key).unwrap_or("000000000000".into()) };
        Scope { access_key: access_key.into(), region: region.into(), service: service.into(), account }
    }

    fn parse(credential: &str) -> Option<Scope> {
        // access-key/date/region/service/aws4_request
        let mut p = credential.rsplitn(5, '/');
        p.next().filter(|end| *end == "aws4_request")?;
        let (service, region, _date, key) = (p.next()?, p.next()?, p.next()?, p.next()?);
        Some(Scope::new(key, region, service))
    }

    fn of(headers: &HeaderMap, query: &[(String, String)]) -> Option<Scope> {
        if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
            let rest = auth.split_once("Credential=")?.1;
            return Scope::parse(rest.split([',', ' ']).next()?);
        }
        Scope::parse(&query.iter().find(|(k, _)| k == "X-Amz-Credential")?.1)
    }

    pub fn account(&self) -> &str {
        &self.account
    }
}

fn origin_allowed(origin: &str, extra: &[String]) -> bool {
    if extra.iter().any(|o| o == origin) {
        return true;
    }
    let Some((_, authority)) = origin.split_once("://") else { return false };
    if authority.starts_with("[::1]") {
        return true;
    }
    let host = authority.split(':').next().unwrap_or("");
    host == "localhost" || host == "127.0.0.1" || host.ends_with(".localhost")
}

/// Refuses names a web page could point at this machine (DNS rebinding).
fn host_allowed(host: &str, extra: &[String]) -> bool {
    if extra.iter().any(|o| o.split_once("://").is_some_and(|(_, a)| a == host)) {
        return true;
    }
    if host.starts_with('[') {
        return true;
    }
    let name = host.split(':').next().unwrap_or("");
    // Names without dots are container names; the rest cannot be public DNS names.
    !name.contains('.')
        || name.ends_with(".localhost")
        || name.ends_with(".internal")
        || name.parse::<std::net::Ipv4Addr>().is_ok()
}

async fn handle(State(app): State<Arc<App>>, req: Request<Body>) -> Response<Body> {
    let started = std::time::Instant::now();
    let request_id = uuid::Uuid::new_v4().simple().to_string().to_uppercase();
    let (method, path) = (req.method().clone(), req.uri().path().to_string());
    let origin = req.headers().get("origin").and_then(|v| v.to_str().ok()).map(String::from);
    let wanted_headers = req.headers().get("access-control-request-headers").cloned();

    // Credentials are not checked, so without this any website open in your
    // browser could read and change local data.
    let host = req.headers().get("host").and_then(|v| v.to_str().ok()).unwrap_or("");
    let blocked = !host_allowed(host, &app.config.allow_origins)
        || origin.as_deref().is_some_and(|o| !origin_allowed(o, &app.config.allow_origins));
    let (service, mut res) = if blocked {
        let e = AwsError::new(403, "AccessForbidden", "This browser origin or host name is not allowed; see --allow-origin");
        ("cors", e.s3_response(&path, &request_id))
    } else if method == Method::OPTIONS {
        ("cors", Response::new(Body::empty()))
    } else {
        dispatch(&app, req, &request_id).await
    };

    let h = res.headers_mut();
    h.insert("x-amz-request-id", HeaderValue::from_str(&request_id).unwrap());
    if let (false, Some(o)) = (blocked, origin.and_then(|o| HeaderValue::from_str(&o).ok())) {
        h.insert("access-control-allow-origin", o);
        h.insert("vary", HeaderValue::from_static("Origin"));
        h.insert("access-control-allow-methods", HeaderValue::from_static("GET, PUT, POST, DELETE, HEAD"));
        // "*" does not cover response headers a page wants to read by name in every browser.
        h.insert("access-control-expose-headers", HeaderValue::from_static(
            "ETag, Content-Length, Content-Range, Last-Modified, x-amz-request-id, x-amz-version-id, x-amz-delete-marker, x-amz-restore, x-amz-storage-class, x-amz-checksum-crc32, x-amz-checksum-crc64nvme, x-amz-checksum-sha256",
        ));
        if let Some(w) = wanted_headers {
            h.insert("access-control-allow-headers", w);
        }
    }
    println!("{} {service} {method} {path} {}ms", res.status().as_u16(), started.elapsed().as_millis());
    res
}

async fn dispatch(app: &Arc<App>, req: Request<Body>, request_id: &str) -> (&'static str, Response<Body>) {
    let path = req.uri().path().to_string();
    if path == "/_health" {
        let body = serde_json::json!({
            "status": "running",
            "version": env!("CARGO_PKG_VERSION"),
            "services": ["s3", "sts", "bedrock", "bedrock-agentcore", "sqs", "sns", "events", "dynamodb", "kms", "secretsmanager", "ssm", "iam"],
        });
        let res = Response::builder().header("content-type", "application/json");
        return ("health", res.body(Body::from(body.to_string())).unwrap());
    }
    if path == "/" && req.headers().get("accept").is_some_and(|a| a.to_str().is_ok_and(|a| a.contains("text/html"))) {
        let res = Response::builder().status(302).header("location", "/_console/");
        return ("console", res.body(Body::empty()).unwrap());
    }
    if path == "/_console" || path.starts_with("/_console/") {
        return ("console", console::handle(app, req).await);
    }
    let Some(query) = util::parse_form(req.uri().query().unwrap_or("")) else {
        let e = AwsError::new(400, "InvalidURI", "Couldn't parse the specified URI.");
        return ("s3", e.s3_response(&path, request_id));
    };
    let scope = Scope::of(req.headers(), &query);
    // Bedrock also accepts its own API keys, which carry no region or service.
    let bearer = req.headers().get("authorization").is_some_and(|a| a.as_bytes().starts_with(b"Bearer "));
    if bearer && path.starts_with("/model/") {
        return ("bedrock", bedrock::handle(&app.model, req).await);
    }
    // Links in SNS messages are opened without a signature.
    if scope.is_none() && query.iter().any(|(k, v)| k == "Action" && (v == "ConfirmSubscription" || v == "Unsubscribe")) {
        return ("sns", app.sns.handle(req, None, request_id).await);
    }
    // Signing in with a web identity happens before there are credentials to sign with.
    if scope.is_none() && path == "/" && req.method() == Method::POST && req.headers().get("content-type").is_some_and(|t| t.as_bytes().starts_with(b"application/x-www-form-urlencoded")) {
        return ("sts", sts::handle(&app.iam, &app.kv, req, &Scope::new("", "us-east-1", "sts"), request_id).await);
    }
    let is_json = req.headers().contains_key("x-amz-target");
    match scope.as_ref().map(|s| s.service.as_str()) {
        // Unsigned requests are public S3 reads, unless they name a JSON operation.
        Some("s3") => ("s3", s3::handle(&app.s3, req, query, scope, request_id).await),
        None if !is_json => ("s3", s3::handle(&app.s3, req, query, scope, request_id).await),
        Some("sts") => ("sts", sts::handle(&app.iam, &app.kv, req, scope.as_ref().unwrap(), request_id).await),
        Some("iam") => ("iam", app.iam.handle(req, scope.as_ref().unwrap(), request_id).await),
        Some("kms") => ("kms", app.kms.handle(req, scope.as_ref().unwrap()).await),
        Some("secretsmanager") => ("secrets", app.secrets.handle(req, scope.as_ref().unwrap()).await),
        Some("ssm") => ("ssm", app.ssm.handle(req, scope.as_ref().unwrap()).await),
        Some("sns") => ("sns", app.sns.handle(req, scope.as_ref(), request_id).await),
        Some("events") => ("events", app.events.handle(req, scope.as_ref().unwrap()).await),
        Some("dynamodb") => ("dynamodb", app.dynamo.handle(req, scope.as_ref().unwrap()).await),
        Some("sqs") => ("sqs", app.sqs.handle(req, scope.as_ref().unwrap()).await),
        Some("bedrock") => ("bedrock", bedrock::handle(&app.model, req).await),
        Some("bedrock-agentcore") => ("agentcore", app.agents.handle(req, query, scope.as_ref().unwrap()).await),
        other => {
            let e = AwsError::not_implemented(format!("The {} service", other.unwrap_or("requested")));
            let json = is_json
                || req.headers().get("content-type").is_some_and(|v| v.as_bytes().starts_with(b"application/json"));
            ("unsupported", if json { e.json_response() } else { e.query_response(request_id) })
        }
    }
}

pub async fn serve(addr: SocketAddr, config: Config) -> std::io::Result<()> {
    let s3 = Arc::new(s3::store::Store::open(&config.data_dir).map_err(|e| std::io::Error::other(e.message))?);
    let kv = Arc::new(kv::Kv::open(&config.data_dir).map_err(|e| std::io::Error::other(e.message))?);
    let sqs = sqs::Sqs::open(&config.data_dir, kv.clone()).map_err(|e| std::io::Error::other(e.message))?;
    let dynamo = dynamo::Dynamo::open(&config.data_dir, kv.clone()).map_err(|e| std::io::Error::other(e.message))?;
    let kms = kms::Kms::new(kv.clone());
    let secrets = secrets::Secrets::new(kv.clone(), kms.clone());
    let ssm = ssm::Ssm::new(kv.clone(), kms.clone(), secrets.clone());
    let iam = iam::Iam::new(kv.clone());
    if let Some(path) = &config.seed {
        seed::apply(&s3, &sqs, &dynamo, (&secrets, &ssm, &iam), path).await.map_err(|e| std::io::Error::other(format!("{}: {e}", path.display())))?;
    }
    let model = Arc::new(model::Model::open(&config.data_dir)?);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let agents = agentcore::AgentCore::new(kv.clone(), model.in_container, listener.local_addr()?.port()).map_err(|e| std::io::Error::other(e.message))?;
    // Another computer or container may need a different name for this address.
    let base = std::env::var("HOMECLOUD_URL").ok().filter(|u| !u.is_empty()).unwrap_or(format!("http://localhost:{}", listener.local_addr()?.port()));
    let sns = sns::Sns::new(kv.clone(), sqs.clone(), model.in_container, base);
    let events = events::Events::open(&config.data_dir, kv.clone(), sqs.clone(), sns.clone()).map_err(|e| std::io::Error::other(e.message))?;
    tokio::spawn(events.clone().watch());
    tokio::spawn(dynamo.clone().watch());
    // Clear away agents left by a crash before any new ones can start.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), agents.remove_all()).await;
    tokio::spawn(agents.clone().watch());
    println!("Listening on http://{} with data in {}", listener.local_addr()?, config.data_dir.display());
    let app = Router::new().fallback(handle).with_state(Arc::new(App { config, s3, model, agents: agents.clone(), sqs, sns, events, dynamo, kv, kms, secrets, ssm, iam }));
    // Long replies must not keep the emulator from stopping.
    tokio::select! {
        r = axum::serve(listener, app) => r?,
        _ = shutdown() => {}
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(8), agents.remove_all()).await;
    Ok(())
}

async fn shutdown() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn credential_scope() {
        let s = Scope::parse("123456789012/20260101/us-west-2/s3/aws4_request").unwrap();
        assert_eq!((s.region.as_str(), s.service.as_str(), s.account()), ("us-west-2", "s3", "123456789012"));
        assert_eq!(Scope::parse("nonsense"), None);
    }
    #[test]
    fn origins() {
        for ok in ["http://localhost:3000", "https://127.0.0.1", "http://app.localhost:80", "http://[::1]:3000"] {
            assert!(origin_allowed(ok, &[]), "{ok}");
        }
        for bad in ["https://evil.com", "http://localhost.evil.com", "null"] {
            assert!(!origin_allowed(bad, &[]), "{bad}");
        }
        for ok in ["127.0.0.1:4566", "localhost", "pics.s3.localhost:4566", "emulator:4566", "host.docker.internal:4566", "[::1]:4566"] {
            assert!(host_allowed(ok, &[]), "{ok}");
        }
        assert!(!host_allowed("rebind.evil.com:4566", &[]));
        assert!(origin_allowed("https://my.app", &["https://my.app".into()]));
    }
}
