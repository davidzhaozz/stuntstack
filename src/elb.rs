//! Application load balancers: listeners, rules, health checks, and the proxy behind them.
use crate::{Scope, containers::Containers, error::{AwsError, Result}, httpevent, kv::Kv, lambda::{Lambda, Options}, query, util::{iso, now_ms, parse_form, reach}};
use axum::{body::Body, http::{HeaderMap, Request, Response}};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::{Arc, Mutex, MutexGuard, OnceLock, atomic::{AtomicUsize, Ordering::Relaxed}}, time::Duration};

const NS: &str = "http://elasticloadbalancing.amazonaws.com/doc/2015-12-01/";
const BALANCER: &str = "elb-balancer";
const GROUP: &str = "elb-group";
const LISTENER: &str = "elb-listener";

/// One place that traffic can go.
#[derive(Clone, Default)]
struct Target {
    id: String,
    port: u64,
    /// The task it belongs to, for targets that ECS added.
    owner: Option<String>,
    /// How to reach it from here, when that differs from its own address.
    near: Option<String>,
    state: &'static str,
    why: String,
    good: u32,
    bad: u32,
    checked: i64,
}

pub struct Elb {
    kv: Arc<Kv>,
    pub lambda: OnceLock<Arc<Lambda>>,
    http: reqwest::Client,
    in_container: bool,
    port: String,
    lock: Mutex<()>,
    targets: Mutex<HashMap<String, Vec<Target>>>,
    turn: AtomicUsize,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
fn error(code: &'static str, m: impl Into<String>) -> AwsError {
    AwsError::new(400, code, m)
}
fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}
fn need<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().filter(|s| !s.is_empty()).ok_or_else(|| error("ValidationError", format!("{k} is required")))
}
fn plain(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() { o.retain(|k, _| !k.starts_with('_')); }
    v
}
/// Text matched with `*` and `?`.
fn like(p: &str, s: &str) -> bool {
    let r: String = p.chars().map(|c| match c { '*' => ".*".into(), '?' => ".".into(), c => regex_lite::escape(&c.to_string()) }).collect();
    regex_lite::Regex::new(&format!("^(?s:{r})$")).is_ok_and(|r| r.is_match(s))
}
/// Whether a status is in a list such as `200,202` or `200-299`.
fn matches_code(m: &str, status: u16) -> bool {
    m.split(',').any(|p| match p.trim().split_once('-') { Some((a, b)) => a.parse().is_ok_and(|a: u16| a <= status) && b.parse().is_ok_and(|b: u16| status <= b), None => p.trim().parse() == Ok(status) })
}

struct Ask<'a> {
    method: &'a str,
    path: &'a str,
    host: &'a str,
    query: Vec<(String, String)>,
    headers: &'a HeaderMap,
}

fn holds(c: &Value, a: &Ask) -> bool {
    let values = |k: &str| -> Vec<String> { list(if c[k]["Values"].is_null() { &c["Values"] } else { &c[k]["Values"] }).filter_map(|v| v.as_str().map(String::from)).collect() };
    match text(c, "Field") {
        "path-pattern" => values("PathPatternConfig").iter().any(|p| like(p, a.path)),
        "host-header" => values("HostHeaderConfig").iter().any(|p| like(&p.to_lowercase(), &a.host.to_lowercase())),
        "http-request-method" => values("HttpRequestMethodConfig").iter().any(|m| m == a.method),
        "source-ip" => values("SourceIpConfig").iter().any(|r| ["127.0.0.1/32", "127.0.0.0/8", "0.0.0.0/0"].contains(&r.as_str())),
        "http-header" => a.headers.get_all(text(&c["HttpHeaderConfig"], "HttpHeaderName").to_lowercase()).iter().filter_map(|v| v.to_str().ok()).any(|h| values("HttpHeaderConfig").iter().any(|p| like(&p.to_lowercase(), &h.to_lowercase()))),
        "query-string" => list(&c["QueryStringConfig"]["Values"]).any(|w| a.query.iter().any(|(k, v)| w["Key"].as_str().is_none_or(|p| like(p, k)) && like(text(w, "Value"), v))),
        _ => false,
    }
}

impl Elb {
    pub fn new(kv: Arc<Kv>, c: &Containers, base: &str) -> Result<Arc<Elb>> {
        let port = base.rsplit(':').next().filter(|p| p.bytes().all(|b| b.is_ascii_digit())).unwrap_or("80").to_string();
        // Targets added by hand are kept; those from ECS come back with their tasks.
        let targets = kv.list(GROUP)?.iter().map(|g| (text(g, "TargetGroupArn").to_string(), list(&g["_targets"]).map(|t| Target { id: text(t, "Id").into(), port: t["Port"].as_u64().unwrap_or(0), state: "initial", ..Default::default() }).collect())).collect();
        let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).no_proxy().build().map_err(|e| AwsError::new(500, "InternalError", e.to_string()))?;
        Ok(Arc::new(Elb { kv, lambda: OnceLock::new(), http, in_container: c.in_container, port, lock: Mutex::default(), targets: Mutex::new(targets), turn: AtomicUsize::new(0) }))
    }

    pub async fn handle(&self, req: Request<Body>, scope: &Scope, request_id: &str) -> Response<Body> {
        let go = async {
            let (op, input) = query::read(req).await?;
            if input["Version"] == "2012-06-01" {
                return Err(AwsError::not_implemented("The older kind of load balancer (Classic)"));
            }
            Ok((tokio::task::block_in_place(|| self.call(&op, &input, scope))?, op))
        };
        go.await.map_or_else(|e: AwsError| e.query_response(request_id), |(v, op)| query::reply(&op, NS, request_id, &v))
    }

    // ---- used by ECS ----

    pub fn has_group(&self, arn: &str) -> bool {
        self.kv.get(GROUP, arn).is_ok_and(|g| g.is_some())
    }
    pub fn attach(&self, group: &str, owner: &str, ip: &str, port: u64, near: &str) {
        lock(&self.targets).entry(group.into()).or_default().push(Target { id: ip.into(), port, owner: Some(owner.into()), near: Some(near.into()), state: "initial", why: "Elb.RegistrationInProgress".into(), ..Default::default() });
    }
    pub fn detach(&self, owner: &str) {
        for t in lock(&self.targets).values_mut() { t.retain(|t| t.owner.as_deref() != Some(owner)); }
    }
    /// How a task is doing in a target group. Groups that no listener uses are not checked.
    pub fn state(&self, group: &str, owner: &str) -> Option<String> {
        lock(&self.targets).get(group)?.iter().find(|t| t.owner.as_deref() == Some(owner)).map(|t| t.state.to_string())
    }

    // ---- health ----

    fn in_use(&self, group: &str) -> bool {
        self.kv.list(LISTENER).unwrap_or_default().iter().any(|l| l.to_string().contains(group))
    }

    fn address(&self, t: &Target, group: &Value) -> std::result::Result<reqwest::Url, String> {
        let scheme = if group["Protocol"] == "HTTPS" { "https" } else { "http" };
        match &t.near { Some(n) => format!("{scheme}://{n}").parse().map_err(|_| "bad address".into()), None => reach(&format!("{scheme}://{}:{}", t.id, t.port), self.in_container) }
    }

    pub async fn watch(self: Arc<Self>) {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            for g in tokio::task::block_in_place(|| self.kv.list(GROUP)).unwrap_or_default() {
                let arn = text(&g, "TargetGroupArn");
                let all = lock(&self.targets).get(arn).cloned().unwrap_or_default();
                if all.is_empty() {
                    continue;
                }
                let used = tokio::task::block_in_place(|| self.in_use(arn));
                let number = |k: &str, d: i64| g[k].as_i64().unwrap_or(d);
                // New targets are checked quickly, so that starting up locally does not take minutes.
                let every = number("HealthCheckIntervalSeconds", 30) * 1000;
                let due: Vec<Target> = all.into_iter().filter(|t| now_ms() - t.checked >= if t.state == "healthy" { every.min(10_000) } else { every.min(1000) }).collect();
                let results = futures_util::future::join_all(due.into_iter().map(|t| {
                    let (me, g) = (&self, &g);
                    async move {
                        if !used || g["TargetType"] == "lambda" || g["HealthCheckEnabled"] == false {
                            return (t, None);
                        }
                        let check = async {
                            let mut u = me.address(&t, g)?;
                            if let Some(p) = text(g, "HealthCheckPort").parse::<u16>().ok().filter(|_| t.near.is_none()) { let _ = u.set_port(Some(p)); }
                            let u = u.join(g["HealthCheckPath"].as_str().unwrap_or("/")).map_err(|e| e.to_string())?;
                            let r = me.http.get(u).header("user-agent", "ELB-HealthChecker/2.0").timeout(Duration::from_secs(number("HealthCheckTimeoutSeconds", 5) as u64)).send().await
                                .map_err(|e| if e.is_timeout() { "Target.Timeout Request timed out".to_string() } else { "Target.FailedHealthChecks Health checks failed".into() })?;
                            let s = r.status().as_u16();
                            if matches_code(g["Matcher"]["HttpCode"].as_str().unwrap_or("200"), s) { Ok(()) } else { Err(format!("Target.ResponseCodeMismatch Health checks failed with these codes: [{s}]")) }
                        };
                        let r: std::result::Result<(), String> = check.await;
                        (t, Some(r))
                    }
                })).await;
                let mut held = lock(&self.targets);
                for (was, r) in results {
                    let Some(t) = held.get_mut(arn).and_then(|a| a.iter_mut().find(|t| t.id == was.id && t.port == was.port && t.owner == was.owner)) else { continue };
                    t.checked = now_ms();
                    match r {
                        None => (t.state, t.why) = if used || g["TargetType"] == "lambda" { ("healthy", String::new()) } else { ("unused", "Target.NotInUse Target group is not configured to receive traffic from the load balancer".into()) },
                        Some(Ok(())) => {
                            (t.good, t.bad) = (t.good + 1, 0);
                            // The first success is enough for a new target.
                            if t.state != "unhealthy" || i64::from(t.good) >= number("HealthyThresholdCount", 5).min(2) { (t.state, t.why) = ("healthy", String::new()); }
                        }
                        Some(Err(why)) => {
                            (t.good, t.bad) = (0, t.bad + 1);
                            if t.state == "healthy" && i64::from(t.bad) >= number("UnhealthyThresholdCount", 2) || t.state != "healthy" && i64::from(t.bad) >= number("UnhealthyThresholdCount", 2) * (every / 1000).clamp(1, 10) {
                                (t.state, t.why) = ("unhealthy", why);
                            }
                        }
                    }
                }
            }
        }
    }

    // ---- traffic ----

    pub async fn serve(&self, name: &str, path: &str, req: Request<Body>) -> Response<Body> {
        let say = |status: u16, m: &str| Response::builder().status(status).header("server", "awselb/2.0").header("content-type", "text/html").body(Body::from(format!("<html>\r\n<head><title>{status} {m}</title></head>\r\n<body>\r\n<center><h1>{status} {m}</h1></center>\r\n</body>\r\n</html>\r\n"))).unwrap();
        // `name:8080` picks a listener. Otherwise HTTPS comes first, since port 80 often only redirects to it.
        let (name, wanted) = name.split_once(':').map_or((name, None), |(n, p)| (n, p.parse::<i64>().ok()));
        let all = self.kv.list(BALANCER).unwrap_or_default();
        let Some(lb) = all.iter().find(|b| text(b, "DNSName").split('.').next() == Some(name)).or_else(|| all.iter().find(|b| b["LoadBalancerName"] == name)) else { return say(404, "No such load balancer") };
        let mut listeners = self.kv.list(LISTENER).unwrap_or_default();
        listeners.retain(|l| l["LoadBalancerArn"] == lb["LoadBalancerArn"] && wanted.is_none_or(|p| l["Port"] == p));
        listeners.sort_by_key(|l| (l["Protocol"] != "HTTPS", l["Port"].as_i64()));
        let Some(l) = listeners.first() else { return say(503, "The load balancer has no listener") };
        let host = req.headers().get("x-forwarded-host").or(req.headers().get("host")).and_then(|h| h.to_str().ok()).unwrap_or("").to_string();
        let ask = Ask { method: req.method().as_str(), path, host: host.split(':').next().unwrap_or(""), query: parse_form(req.uri().query().unwrap_or("")).unwrap_or_default(), headers: req.headers() };
        let mut rules: Vec<&Value> = list(&l["_rules"]).collect();
        rules.sort_by_key(|r| text(r, "Priority").parse::<i64>().unwrap_or(i64::MAX));
        let actions = rules.into_iter().find(|r| list(&r["Conditions"]).all(|c| holds(c, &ask))).map_or(&l["DefaultActions"], |r| &r["Actions"]);
        let Some(a) = list(actions).last() else { return say(500, "The listener has no action") };
        match text(a, "Type") {
            "fixed-response" => {
                let f = &a["FixedResponseConfig"];
                Response::builder().status(text(f, "StatusCode").parse::<u16>().unwrap_or(200)).header("content-type", f["ContentType"].as_str().unwrap_or("text/plain")).body(Body::from(text(f, "MessageBody").to_string())).unwrap()
            }
            "redirect" => {
                let f = &a["RedirectConfig"];
                let (proto, port) = (l["Protocol"].as_str().unwrap_or("HTTP").to_lowercase(), l["Port"].to_string());
                let q = req.uri().query().unwrap_or("");
                let fill = |k: &str, d: &str| f[k].as_str().unwrap_or(d).replace("#{protocol}", &proto).replace("#{host}", ask.host).replace("#{port}", &port).replace("#{path}", path.trim_start_matches('/')).replace("#{query}", q);
                let (query, scheme, to) = (fill("Query", "#{query}"), fill("Protocol", "#{protocol}").to_lowercase(), fill("Port", "#{port}"));
                let shown = if (scheme.as_str(), to.as_str()) == ("https", "443") || (scheme.as_str(), to.as_str()) == ("http", "80") { String::new() } else { format!(":{to}") };
                let url = format!("{scheme}://{}{shown}{}{}{query}", fill("Host", "#{host}"), fill("Path", "/#{path}"), if query.is_empty() { "" } else { "?" });
                Response::builder().status(if f["StatusCode"] == "HTTP_301" { 301 } else { 302 }).header("location", url).body(Body::empty()).unwrap()
            }
            _ => {
                let groups: Vec<(String, u64)> = if a["TargetGroupArn"].is_string() { vec![(text(a, "TargetGroupArn").into(), 1)] } else { list(&a["ForwardConfig"]["TargetGroups"]).map(|g| (text(g, "TargetGroupArn").into(), g["Weight"].as_u64().or(text(g, "Weight").parse().ok()).unwrap_or(1))).collect() };
                let turn = self.turn.fetch_add(1, Relaxed);
                // Weights: walk through the groups by their share of every round of calls.
                let total: u64 = groups.iter().map(|g| g.1).sum();
                let mut at = if total > 0 { u64::from(uuid::Uuid::new_v4().as_u128() as u32) % total } else { 0 };
                let Some((arn, _)) = groups.iter().find(|g| if at < g.1 { true } else { at -= g.1; false }) else { return say(503, "Service Temporarily Unavailable") };
                let Ok(Some(g)) = self.kv.get(GROUP, arn) else { return say(503, "Service Temporarily Unavailable") };
                self.forward(&g, l, path, turn, req).await.unwrap_or_else(|(s, m)| { println!("load balancer {name}: {s} {m}"); say(s, match s { 502 => "Bad Gateway", 504 => "Gateway Time-out", _ => "Service Temporarily Unavailable" }) })
            }
        }
    }

    async fn forward(&self, g: &Value, l: &Value, path: &str, turn: usize, mut req: Request<Body>) -> std::result::Result<Response<Body>, (u16, String)> {
        let all = lock(&self.targets).get(text(g, "TargetGroupArn")).cloned().unwrap_or_default();
        if g["TargetType"] == "lambda" {
            let (Some(t), Some(lambda)) = (all.first(), self.lambda.get()) else { return Err((503, "the target group has no function".into())) };
            let (head, body) = req.into_parts();
            let b = axum::body::to_bytes(body, 1 << 20).await.map_err(|e| (413, e.to_string()))?;
            let (text, encoded) = httpevent::body(&head.headers, &b);
            let query: serde_json::Map<_, _> = parse_form(head.uri.query().unwrap_or("")).unwrap_or_default().into_iter().map(|(k, v)| (k, json!(v))).collect();
            let headers: serde_json::Map<_, _> = head.headers.iter().map(|(k, v)| (k.to_string(), json!(String::from_utf8_lossy(v.as_bytes())))).collect();
            let e = json!({"requestContext": {"elb": {"targetGroupArn": g["TargetGroupArn"]}}, "httpMethod": head.method.as_str(), "path": path, "queryStringParameters": query, "headers": headers, "body": if text.is_null() { json!("") } else { text }, "isBase64Encoded": encoded});
            let done = lambda.invoke(&t.id, e.to_string().into(), Options::default()).await.map_err(|e| (502, e.message))?;
            let failed = done.error.is_some();
            let b = done.bytes().await;
            return if failed { Err((502, String::from_utf8_lossy(&b).into())) } else { httpevent::response(&b, false).ok_or((502, "the function's answer has no statusCode".into())) };
        }
        // Without healthy targets AWS tries all of them.
        let healthy: Vec<&Target> = all.iter().filter(|t| t.state == "healthy").collect();
        let pool = if healthy.is_empty() { all.iter().collect() } else { healthy };
        if pool.is_empty() {
            return Err((503, "the target group has no targets".into()));
        }
        let t = pool[turn % pool.len()];
        let mut url = self.address(t, g).map_err(|e| (502, e))?;
        url.set_path("");
        let whole = format!("{}{path}{}", url.as_str().trim_end_matches('/'), req.uri().query().map_or(String::new(), |q| format!("?{q}")));
        let socket = req.headers().get("upgrade").is_some_and(|u| u.as_bytes().eq_ignore_ascii_case(b"websocket"));
        let upgrade = socket.then(|| hyper::upgrade::on(&mut req));
        let (head, body) = req.into_parts();
        let mut out = self.http.request(head.method.clone(), whole);
        for (k, v) in &head.headers {
            if socket || !["connection", "keep-alive", "transfer-encoding", "te", "trailer", "upgrade"].contains(&k.as_str()) { out = out.header(k, v); }
        }
        let before = head.headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()).map_or(String::new(), |v| format!("{v}, "));
        out = out.header("x-forwarded-for", format!("{before}127.0.0.1")).header("x-forwarded-proto", text(l, "Protocol").to_lowercase()).header("x-forwarded-port", l["Port"].to_string());
        if !head.headers.contains_key("x-amzn-trace-id") {
            out = out.header("x-amzn-trace-id", format!("Root={}", crate::xray::Trace::read(None, false).root));
        }
        if !socket && head.headers.contains_key("content-length") | head.headers.contains_key("transfer-encoding") {
            out = out.body(reqwest::Body::wrap_stream(body.into_data_stream()));
        }
        let r = tokio::time::timeout(Duration::from_secs(60), out.send()).await.map_err(|_| (504, "the target took over 60 seconds".to_string()))?.map_err(|e| (502, e.to_string()))?;
        let mut back = Response::builder().status(r.status());
        for (k, v) in r.headers() {
            if socket || !["connection", "keep-alive", "transfer-encoding"].contains(&k.as_str()) { back = back.header(k, v); }
        }
        if let (101, Some(ours)) = (r.status().as_u16(), upgrade) {
            tokio::spawn(async move {
                if let (Ok(a), Ok(mut b)) = tokio::join!(ours, r.upgrade()) {
                    let _ = tokio::io::copy_bidirectional(&mut hyper_util::rt::TokioIo::new(a), &mut b).await;
                }
            });
            return Ok(back.body(Body::empty()).unwrap());
        }
        Ok(back.body(Body::from_stream(r.bytes_stream())).unwrap())
    }

    /// Everything the web interface shows, in one piece.
    pub fn overview(&self) -> Result<Value> {
        let (listeners, groups) = (self.kv.list(LISTENER)?, self.kv.list(GROUP)?);
        let held = lock(&self.targets);
        Ok(self.kv.list(BALANCER)?.into_iter().map(|b| {
            let mut mine: Vec<&Value> = listeners.iter().filter(|l| l["LoadBalancerArn"] == b["LoadBalancerArn"]).collect();
            mine.sort_by_key(|l| l["Port"].as_i64());
            let used = json!(mine).to_string();
            json!({"arn": b["LoadBalancerArn"], "name": b["LoadBalancerName"], "dns": b["DNSName"],
                "listeners": mine.iter().map(|l| {
                    let mut rules: Vec<Value> = list(&l["_rules"]).cloned().collect();
                    rules.sort_by_key(|r| text(r, "Priority").parse::<i64>().unwrap_or(0));
                    rules.push(json!({"Priority": "default", "Conditions": [], "Actions": l["DefaultActions"]}));
                    json!({"port": l["Port"], "protocol": l["Protocol"], "rules": rules})
                }).collect::<Vec<_>>(),
                "groups": groups.iter().filter(|g| used.contains(text(g, "TargetGroupArn"))).map(|g| json!({"arn": g["TargetGroupArn"], "name": g["TargetGroupName"], "check": g["HealthCheckPath"],
                    "targets": held.get(text(g, "TargetGroupArn")).into_iter().flatten().map(|t| json!({"id": t.id, "port": t.port, "state": t.state, "why": t.why, "task": t.owner})).collect::<Vec<_>>()})).collect::<Vec<_>>()})
        }).collect())
    }

    // ---- the API ----

    fn check_actions(&self, actions: &Value) -> Result<Value> {
        let mut all = actions.as_array().cloned().unwrap_or_default();
        if all.is_empty() {
            return Err(error("ValidationError", "At least one action is required"));
        }
        for a in &mut all {
            match text(a, "Type") {
                "forward" => {
                    if a["TargetGroupArn"].is_null() && list(&a["ForwardConfig"]["TargetGroups"]).count() == 1 { a["TargetGroupArn"] = a["ForwardConfig"]["TargetGroups"][0]["TargetGroupArn"].clone(); }
                    if a["TargetGroupArn"].is_string() && a["ForwardConfig"].is_null() { a["ForwardConfig"] = json!({"TargetGroups": [{"TargetGroupArn": a["TargetGroupArn"], "Weight": 1}], "TargetGroupStickinessConfig": {"Enabled": false}}); }
                    if a["ForwardConfig"]["TargetGroupStickinessConfig"]["Enabled"] == "true" { return Err(AwsError::not_implemented("Sticky target groups")); }
                    for g in list(&a["ForwardConfig"]["TargetGroups"]) {
                        if !self.has_group(text(g, "TargetGroupArn")) { return Err(error("TargetGroupNotFound", "One or more target groups not found")); }
                    }
                }
                "redirect" | "fixed-response" => {}
                t => return Err(AwsError::not_implemented(format!("The load balancer action {t}"))),
            }
        }
        Ok(json!(all))
    }

    fn listener(&self, arn: &str) -> Result<Value> {
        self.kv.get(LISTENER, arn)?.ok_or_else(|| error("ListenerNotFound", "One or more listeners not found"))
    }
    /// The listener that a rule belongs to, and the rule's place in it.
    fn rule(&self, arn: &str) -> Result<(Value, usize)> {
        for l in self.kv.list(LISTENER)? {
            let n = list(&l["_rules"]).position(|r| r["RuleArn"] == arn);
            if let Some(n) = n { return Ok((l, n)); }
        }
        Err(error("RuleNotFound", "One or more rules not found"))
    }

    pub fn call(&self, op: &str, input: &Value, scope: &Scope) -> Result<Value> {
        let _guard = lock(&self.lock);
        let place = format!("arn:aws:elasticloadbalancing:{}:{}:", scope.region, scope.account());
        let id = || uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
        let asked = |k: &str| -> Option<Vec<String>> { input[k].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()) };
        let number = |k: &str| input[k].as_str().and_then(|v| v.parse::<i64>().ok());
        let attributes = |old: &Value| {
            let mut all = old.as_object().cloned().unwrap_or_default();
            for a in list(&input["Attributes"]) { all.insert(text(a, "Key").into(), a["Value"].clone()); }
            json!(all)
        };
        let shown = |a: &Value| -> Value { json!({"Attributes": a.as_object().into_iter().flatten().map(|(k, v)| json!({"Key": k, "Value": v})).collect::<Vec<_>>()}) };
        // Looks for things by name or ARN, and says so when one is missing.
        let find = |kind: &str, key: &str, name: &str, code: &'static str, what: &str| -> Result<Vec<Value>> {
            let mut all = self.kv.list(kind)?;
            all.retain(|x| text(x, key).starts_with(&place));
            for (list, k) in [(asked(&format!("{}s", key)), key), (asked("Names"), name)] {
                if let Some(w) = list.filter(|w| !w.is_empty()) {
                    all.retain(|x| w.iter().any(|w| x[k] == w.as_str()));
                    if all.len() < w.len() { return Err(error(code, format!("One or more {what} not found"))); }
                }
            }
            Ok(all)
        };
        match op {
            "CreateLoadBalancer" => {
                let name = need(input, "Name")?;
                if name.len() > 32 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') || name.starts_with('-') || name.ends_with('-') {
                    return Err(error("ValidationError", format!("The load balancer name '{name}' must be 1 to 32 letters, numbers or hyphens")));
                }
                if input["Type"].as_str().is_some_and(|t| t != "application") {
                    return Err(AwsError::not_implemented("Network and gateway load balancers"));
                }
                let subnets: Vec<Value> = input["Subnets"].as_array().cloned().unwrap_or_else(|| list(&input["SubnetMappings"]).map(|m| m["SubnetId"].clone()).collect());
                if subnets.is_empty() {
                    return Err(error("ValidationError", "At least two subnets in two different Availability Zones must be specified"));
                }
                if self.kv.list(BALANCER)?.iter().any(|b| b["LoadBalancerName"] == name && text(b, "LoadBalancerArn").starts_with(&place)) {
                    return Err(error("DuplicateLoadBalancerName", "A load balancer with the same name exists, but with different settings"));
                }
                let id = id();
                let arn = format!("{place}loadbalancer/app/{name}/{id}");
                let zones: Vec<_> = subnets.iter().enumerate().map(|(i, s)| json!({"ZoneName": format!("{}{}", scope.region, (b'a' + (i % 3) as u8) as char), "SubnetId": s, "LoadBalancerAddresses": []})).collect();
                let b = json!({"LoadBalancerArn": arn, "DNSName": format!("{}-{}.elb.{}.localhost:{}", name.to_lowercase(), &id[..8], scope.region, self.port), "CanonicalHostedZoneId": "Z35SXDOTRQ7X7K", "CreatedTime": iso(now_ms()), "LoadBalancerName": name, "Scheme": input["Scheme"].as_str().unwrap_or("internet-facing"), "VpcId": "vpc-local", "State": {"Code": "active"},
                    "Type": "application", "AvailabilityZones": zones, "SecurityGroups": input["SecurityGroups"].as_array().cloned().unwrap_or_default(), "IpAddressType": input["IpAddressType"].as_str().unwrap_or("ipv4"), "_tags": input["Tags"], "_attributes": {"idle_timeout.timeout_seconds": "60", "deletion_protection.enabled": "false", "routing.http2.enabled": "true"}});
                self.kv.put(BALANCER, &arn, &b)?;
                Ok(json!({"LoadBalancers": [plain(b)]}))
            }
            "DescribeLoadBalancers" => Ok(json!({"LoadBalancers": find(BALANCER, "LoadBalancerArn", "LoadBalancerName", "LoadBalancerNotFound", "load balancers")?.into_iter().map(plain).collect::<Vec<_>>()})),
            "DeleteLoadBalancer" => {
                let arn = need(input, "LoadBalancerArn")?;
                if self.kv.get(BALANCER, arn)?.is_some_and(|b| b["_attributes"]["deletion_protection.enabled"] == "true") {
                    return Err(error("OperationNotPermitted", "Load balancer cannot be deleted because deletion protection is enabled"));
                }
                for l in self.kv.list(LISTENER)?.iter().filter(|l| l["LoadBalancerArn"] == arn) { self.kv.delete(LISTENER, text(l, "ListenerArn"))?; }
                self.kv.delete(BALANCER, arn)?;
                Ok(json!({}))
            }
            "ModifyLoadBalancerAttributes" | "DescribeLoadBalancerAttributes" | "SetSecurityGroups" | "SetSubnets" => {
                let arn = need(input, "LoadBalancerArn")?;
                let mut b = self.kv.get(BALANCER, arn)?.ok_or_else(|| error("LoadBalancerNotFound", "One or more load balancers not found"))?;
                if op == "SetSubnets" {
                    b["AvailabilityZones"] = list(&input["Subnets"]).enumerate().map(|(i, s)| json!({"ZoneName": format!("{}{}", scope.region, (b'a' + (i % 3) as u8) as char), "SubnetId": s})).collect();
                } else if op == "SetSecurityGroups" { b["SecurityGroups"] = input["SecurityGroups"].clone(); }
                b["_attributes"] = attributes(&b["_attributes"]);
                self.kv.put(BALANCER, arn, &b)?;
                Ok(match op { "SetSubnets" => json!({"AvailabilityZones": b["AvailabilityZones"]}), "SetSecurityGroups" => json!({"SecurityGroupIds": b["SecurityGroups"]}), _ => shown(&b["_attributes"]) })
            }

            "CreateTargetGroup" | "ModifyTargetGroup" => {
                let new = op == "CreateTargetGroup";
                let mut g = if new {
                    let name = need(input, "Name")?;
                    let kind = input["TargetType"].as_str().unwrap_or("instance");
                    if !["instance", "ip", "lambda"].contains(&kind) { return Err(AwsError::not_implemented(format!("The target type {kind}"))); }
                    if kind != "lambda" && !matches!(text(input, "Protocol"), "HTTP" | "HTTPS") { return Err(AwsError::not_implemented("Target groups for protocols other than HTTP and HTTPS")); }
                    if input["ProtocolVersion"].as_str().is_some_and(|v| v != "HTTP1") { return Err(AwsError::not_implemented("HTTP/2 and gRPC target groups")); }
                    if self.kv.list(GROUP)?.iter().any(|g| g["TargetGroupName"] == name && text(g, "TargetGroupArn").starts_with(&place)) {
                        return Err(error("DuplicateTargetGroupName", "A target group with the same name exists, but with different settings"));
                    }
                    let mut g = json!({"TargetGroupArn": format!("{place}targetgroup/{name}/{}", id()), "TargetGroupName": name, "TargetType": kind, "HealthCheckEnabled": kind != "lambda", "HealthCheckIntervalSeconds": if kind == "lambda" { 35 } else { 30 }, "HealthCheckTimeoutSeconds": if kind == "lambda" { 30 } else { 5 }, "HealthyThresholdCount": 5, "UnhealthyThresholdCount": 2, "HealthCheckPath": "/", "Matcher": {"HttpCode": "200"}, "IpAddressType": "ipv4",
                        "_tags": input["Tags"], "_attributes": {"deregistration_delay.timeout_seconds": "300", "stickiness.enabled": "false", "load_balancing.algorithm.type": "round_robin"}});
                    if kind != "lambda" {
                        for (k, v) in [("Protocol", input["Protocol"].clone()), ("Port", json!(number("Port").unwrap_or(80))), ("VpcId", input["VpcId"].clone()), ("ProtocolVersion", json!("HTTP1")), ("HealthCheckProtocol", json!("HTTP")), ("HealthCheckPort", json!("traffic-port"))] { g[k] = v; }
                    }
                    g
                } else { self.kv.get(GROUP, need(input, "TargetGroupArn")?)?.ok_or_else(|| error("TargetGroupNotFound", "One or more target groups not found"))? };
                for k in ["HealthCheckIntervalSeconds", "HealthCheckTimeoutSeconds", "HealthyThresholdCount", "UnhealthyThresholdCount"] { if let Some(n) = number(k) { g[k] = json!(n); } }
                for k in ["HealthCheckPath", "HealthCheckPort", "HealthCheckProtocol", "Matcher"] { if !input[k].is_null() { g[k] = input[k].clone(); } }
                if let Some(e) = input["HealthCheckEnabled"].as_str() { g["HealthCheckEnabled"] = json!(e == "true"); }
                self.kv.put(GROUP, text(&g, "TargetGroupArn"), &g)?;
                g["LoadBalancerArns"] = json!([]);
                Ok(json!({"TargetGroups": [plain(g)]}))
            }
            "DescribeTargetGroups" => {
                let listeners = self.kv.list(LISTENER)?;
                let users = |arn: &str| { let mut v: Vec<Value> = listeners.iter().filter(|l| l.to_string().contains(arn)).map(|l| l["LoadBalancerArn"].clone()).collect(); v.dedup(); v };
                let mut all = find(GROUP, "TargetGroupArn", "TargetGroupName", "TargetGroupNotFound", "target groups")?;
                for g in &mut all { g["LoadBalancerArns"] = json!(users(text(g, "TargetGroupArn"))); }
                if let Some(b) = input["LoadBalancerArn"].as_str() { all.retain(|g| list(&g["LoadBalancerArns"]).any(|x| x == b)); }
                Ok(json!({"TargetGroups": all.into_iter().map(plain).collect::<Vec<_>>()}))
            }
            "DeleteTargetGroup" => {
                let arn = need(input, "TargetGroupArn")?;
                if self.in_use(arn) { return Err(error("ResourceInUse", format!("Target group '{arn}' is currently in use by a listener or a rule"))); }
                self.kv.delete(GROUP, arn)?;
                lock(&self.targets).remove(arn);
                Ok(json!({}))
            }
            "ModifyTargetGroupAttributes" | "DescribeTargetGroupAttributes" => {
                let arn = need(input, "TargetGroupArn")?;
                let mut g = self.kv.get(GROUP, arn)?.ok_or_else(|| error("TargetGroupNotFound", "One or more target groups not found"))?;
                g["_attributes"] = attributes(&g["_attributes"]);
                if g["_attributes"]["stickiness.enabled"] == "true" { return Err(AwsError::not_implemented("Sticky sessions")); }
                self.kv.put(GROUP, arn, &g)?;
                Ok(shown(&g["_attributes"]))
            }
            "RegisterTargets" | "DeregisterTargets" => {
                let arn = need(input, "TargetGroupArn")?;
                let mut g = self.kv.get(GROUP, arn)?.ok_or_else(|| error("TargetGroupNotFound", "One or more target groups not found"))?;
                let default = g["Port"].as_u64().unwrap_or(0);
                let mut held = lock(&self.targets);
                let all = held.entry(arn.into()).or_default();
                for t in list(&input["Targets"]) {
                    let (id, port) = (need(t, "Id")?.to_string(), t["Port"].as_str().and_then(|p| p.parse().ok()));
                    if g["TargetType"] == "instance" { return Err(AwsError::not_implemented("Registering EC2 instances (use target type ip)")); }
                    if op == "RegisterTargets" {
                        let port = port.unwrap_or(default);
                        if !all.iter().any(|x| x.id == id && x.port == port) { all.push(Target { id, port, state: "initial", why: "Elb.RegistrationInProgress".into(), ..Default::default() }); }
                    } else { all.retain(|x| x.id != id || port.is_some_and(|p: u64| p != x.port)); }
                }
                g["_targets"] = all.iter().filter(|t| t.owner.is_none()).map(|t| json!({"Id": t.id, "Port": t.port})).collect();
                self.kv.put(GROUP, arn, &g)?;
                Ok(json!({}))
            }
            "DescribeTargetHealth" => {
                let arn = need(input, "TargetGroupArn")?;
                let g = self.kv.get(GROUP, arn)?.ok_or_else(|| error("TargetGroupNotFound", "One or more target groups not found"))?;
                let held = lock(&self.targets);
                let wanted = input["Targets"].as_array().filter(|t| !t.is_empty());
                let all = held.get(arn).into_iter().flatten().filter(|t| wanted.is_none_or(|w| w.iter().any(|w| w["Id"] == t.id.as_str())));
                Ok(json!({"TargetHealthDescriptions": all.map(|t| {
                    let (reason, about) = t.why.split_once(' ').unwrap_or((&t.why, ""));
                    let mut v = json!({"Target": {"Id": t.id}, "TargetHealth": {"State": t.state, "Reason": Some(reason).filter(|r| !r.is_empty()), "Description": Some(about).filter(|r| !r.is_empty())}});
                    if g["TargetType"] != "lambda" { v["Target"]["Port"] = json!(t.port); v["HealthCheckPort"] = json!(t.port.to_string()); }
                    v
                }).collect::<Vec<_>>()}))
            }

            "CreateListener" | "ModifyListener" => {
                let mut l = if op == "ModifyListener" { self.listener(need(input, "ListenerArn")?)? } else {
                    let b = self.kv.get(BALANCER, need(input, "LoadBalancerArn")?)?.ok_or_else(|| error("LoadBalancerNotFound", "One or more load balancers not found"))?;
                    json!({"ListenerArn": format!("{}/{}", text(&b, "LoadBalancerArn").replace(":loadbalancer/", ":listener/"), id()), "LoadBalancerArn": b["LoadBalancerArn"], "_rules": [], "_tags": input["Tags"]})
                };
                if !matches!(input["Protocol"].as_str().or(l["Protocol"].as_str()), Some("HTTP" | "HTTPS")) { return Err(error("ValidationError", "The listener protocol must be HTTP or HTTPS")); }
                if input["MutualAuthentication"]["Mode"].as_str().is_some_and(|m| m != "off") { return Err(AwsError::not_implemented("Mutual TLS")); }
                for k in ["Protocol", "Certificates", "SslPolicy", "AlpnPolicy"] { if !input[k].is_null() { l[k] = input[k].clone(); } }
                if let Some(p) = number("Port") { l["Port"] = json!(p); }
                if l["Port"].is_null() { return Err(error("ValidationError", "A listener port must be specified")); }
                if l["Protocol"] == "HTTPS" && list(&l["Certificates"]).next().is_none() { return Err(error("ValidationError", "A certificate must be specified for HTTPS listeners")); }
                if !input["DefaultActions"].is_null() || op == "CreateListener" { l["DefaultActions"] = self.check_actions(&input["DefaultActions"])?; }
                if self.kv.list(LISTENER)?.iter().any(|o| o["LoadBalancerArn"] == l["LoadBalancerArn"] && o["Port"] == l["Port"] && o["ListenerArn"] != l["ListenerArn"]) {
                    return Err(error("DuplicateListener", "A listener already exists on this port for this load balancer"));
                }
                self.kv.put(LISTENER, text(&l, "ListenerArn"), &l)?;
                Ok(json!({"Listeners": [plain(l)]}))
            }
            "DescribeListeners" => {
                let mut all = match asked("ListenerArns").filter(|a| !a.is_empty()) {
                    Some(w) => w.iter().map(|a| self.listener(a)).collect::<Result<Vec<_>>>()?,
                    None => {
                        let b = need(input, "LoadBalancerArn")?;
                        if self.kv.get(BALANCER, b)?.is_none() { return Err(error("LoadBalancerNotFound", "One or more load balancers not found")); }
                        self.kv.list(LISTENER)?.into_iter().filter(|l| l["LoadBalancerArn"] == b).collect()
                    }
                };
                all.sort_by_key(|l| l["Port"].as_i64());
                Ok(json!({"Listeners": all.into_iter().map(plain).collect::<Vec<_>>()}))
            }
            "DeleteListener" => {
                let l = self.listener(need(input, "ListenerArn")?)?;
                self.kv.delete(LISTENER, text(&l, "ListenerArn"))?;
                Ok(json!({}))
            }

            "CreateRule" => {
                let mut l = self.listener(need(input, "ListenerArn")?)?;
                let p = number("Priority").filter(|p| (1..=50000).contains(p)).ok_or_else(|| error("ValidationError", "Priority must be between 1 and 50000"))?.to_string();
                if list(&l["_rules"]).any(|r| r["Priority"] == p.as_str()) { return Err(error("PriorityInUse", format!("Priority '{p}' is currently in use"))); }
                if input["Transforms"].is_array() { return Err(AwsError::not_implemented("Rule transforms")); }
                let conditions = check_conditions(&input["Conditions"])?;
                let r = json!({"RuleArn": format!("{}/{}", text(&l, "ListenerArn").replace(":listener/", ":listener-rule/"), id()), "Priority": p, "Conditions": conditions, "Actions": self.check_actions(&input["Actions"])?, "IsDefault": false});
                l["_rules"].as_array_mut().unwrap().push(r.clone());
                self.kv.put(LISTENER, text(&l, "ListenerArn"), &l)?;
                Ok(json!({"Rules": [r]}))
            }
            "ModifyRule" => {
                let (mut l, n) = self.rule(need(input, "RuleArn")?)?;
                if !input["Conditions"].is_null() { l["_rules"][n]["Conditions"] = check_conditions(&input["Conditions"])?; }
                if !input["Actions"].is_null() { l["_rules"][n]["Actions"] = self.check_actions(&input["Actions"])?; }
                self.kv.put(LISTENER, text(&l, "ListenerArn"), &l)?;
                Ok(json!({"Rules": [l["_rules"][n]]}))
            }
            "DeleteRule" => {
                let (mut l, n) = self.rule(need(input, "RuleArn")?)?;
                l["_rules"].as_array_mut().unwrap().remove(n);
                self.kv.put(LISTENER, text(&l, "ListenerArn"), &l)?;
                Ok(json!({}))
            }
            "SetRulePriorities" => {
                let mut out = vec![];
                for p in list(&input["RulePriorities"]) {
                    let (mut l, n) = self.rule(need(p, "RuleArn")?)?;
                    l["_rules"][n]["Priority"] = p["Priority"].clone();
                    self.kv.put(LISTENER, text(&l, "ListenerArn"), &l)?;
                    out.push(l["_rules"][n].clone());
                }
                Ok(json!({"Rules": out}))
            }
            "DescribeRules" => {
                if let Some(w) = asked("RuleArns").filter(|w| !w.is_empty()) {
                    return Ok(json!({"Rules": w.iter().map(|a| self.rule(a).map(|(l, n)| l["_rules"][n].clone())).collect::<Result<Vec<_>>>()?}));
                }
                let l = self.listener(need(input, "ListenerArn")?)?;
                let mut all: Vec<Value> = list(&l["_rules"]).cloned().collect();
                all.sort_by_key(|r| text(r, "Priority").parse::<i64>().unwrap_or(0));
                all.push(json!({"RuleArn": format!("{}/default", text(&l, "ListenerArn").replace(":listener/", ":listener-rule/")), "Priority": "default", "Conditions": [], "Actions": l["DefaultActions"], "IsDefault": true}));
                Ok(json!({"Rules": all}))
            }

            "AddTags" | "RemoveTags" | "DescribeTags" => {
                let mut out = vec![];
                for arn in list(&input["ResourceArns"]).filter_map(Value::as_str) {
                    let kind = if arn.contains(":targetgroup/") { GROUP } else if arn.contains(":loadbalancer/") { BALANCER } else { LISTENER };
                    let Some(mut v) = self.kv.get(kind, arn)? else { return Err(error("LoadBalancerNotFound", format!("'{arn}' not found"))) };
                    let mut tags = v["_tags"].as_array().cloned().unwrap_or_default();
                    tags.retain(|t| !list(&input["Tags"]).any(|n| n["Key"] == t["Key"]) && !list(&input["TagKeys"]).any(|k| *k == t["Key"]));
                    tags.extend(list(&input["Tags"]).cloned());
                    v["_tags"] = json!(tags);
                    self.kv.put(kind, arn, &v)?;
                    out.push(json!({"ResourceArn": arn, "Tags": tags}));
                }
                Ok(if op == "DescribeTags" { json!({"TagDescriptions": out}) } else { json!({}) })
            }
            _ => Err(AwsError::not_implemented(format!("elasticloadbalancing:{op}"))),
        }
    }
}

fn check_conditions(c: &Value) -> Result<Value> {
    let all = c.as_array().filter(|c| !c.is_empty()).ok_or_else(|| error("ValidationError", "At least one condition is required"))?;
    for c in all {
        if !["path-pattern", "host-header", "http-request-method", "source-ip", "http-header", "query-string"].contains(&text(c, "Field")) {
            return Err(error("ValidationError", format!("Condition field '{}' must be one of '[path-pattern, http-request-method, http-header, host-header, query-string, source-ip]'", text(c, "Field"))));
        }
        if c.to_string().contains("RegexValues") { return Err(AwsError::not_implemented("Regular expressions in rule conditions")); }
    }
    Ok(json!(all))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn conditions() {
        let mut h = HeaderMap::new();
        h.insert("x-v", "Beta-2".parse().unwrap());
        let a = Ask { method: "GET", path: "/api/users", host: "Shop.localhost", query: vec![("v".into(), "2".into())], headers: &h };
        let yes = |c: Value| holds(&c, &a);
        assert!(yes(json!({"Field": "path-pattern", "Values": ["/api/*"]})) && !yes(json!({"Field": "path-pattern", "Values": ["/api"]})));
        assert!(yes(json!({"Field": "host-header", "HostHeaderConfig": {"Values": ["shop.*"]}})) && yes(json!({"Field": "http-header", "HttpHeaderConfig": {"HttpHeaderName": "X-V", "Values": ["beta-?"]}})));
        assert!(yes(json!({"Field": "query-string", "QueryStringConfig": {"Values": [{"Key": "v", "Value": "2"}]}})) && !yes(json!({"Field": "http-request-method", "Values": ["POST"]})));
        assert!(matches_code("200,300-302", 301) && !matches_code("200", 204));
    }
}
