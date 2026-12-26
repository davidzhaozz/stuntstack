//! Running functions: one container per concurrent call, spoken to through Lambda's Runtime API.
use super::{Lambda, base_image};
use crate::{error::{AwsError, Result}, sts, util::{iso, now_ms}, xray::{Trace, new_id}};
use axum::{Router, body::Body, extract::State, http::{Request, Response}};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet}, io::Read,
    sync::{Arc, Mutex, MutexGuard, Weak, atomic::{AtomicBool, AtomicI64, Ordering::SeqCst}},
    time::{Duration, Instant},
};
use tokio::sync::{Notify, mpsc, oneshot};

/// How long a function may take to load before its first call. AWS allows 10 seconds, but emulating another processor is slow.
const INIT_LIMIT: Duration = Duration::from_secs(90);
const IDLE_LIMIT: i64 = 300_000;
const MAX_REPLY: usize = 6 << 20;
/// More containers than this at once would overwhelm most computers.
const MAX_RUNNING: usize = 50;

pub struct Job {
    id: String,
    payload: Bytes,
    headers: Vec<(&'static str, String)>,
    taken: oneshot::Sender<()>,
    reply: oneshot::Sender<Answer>,
}

/// What the function sent back.
enum Answer {
    Done { kind: Option<String>, body: mpsc::Receiver<Bytes> },
    Failed(Bytes),
}

struct Env {
    container: String,
    log: (String, String, String, String),
    jobs: mpsc::Sender<Job>,
    queue: tokio::sync::Mutex<mpsc::Receiver<Job>>,
    now: Mutex<Option<(String, oneshot::Sender<Answer>)>>,
    out: mpsc::UnboundedSender<String>,
    /// What this call printed, and when the last line came.
    lines: Mutex<(Vec<String>, Instant)>,
    /// Held until the previous call's last lines are in, so that they stay in order.
    settle: Arc<tokio::sync::Mutex<()>>,
    init_error: Mutex<Option<Bytes>>,
    dead: AtomicBool,
    died: Notify,
    used: AtomicI64,
    server: Mutex<Option<tokio::task::JoinHandle<()>>>,
    started: Instant,
    fresh: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
pub struct Pools {
    idle: Mutex<HashMap<String, Vec<Arc<Env>>>>,
    /// Revisions that have been replaced; their containers go as soon as they are free.
    retired: Mutex<HashSet<String>>,
    running: Mutex<HashMap<String, usize>>,
}

/// Counts a call while it runs.
struct Slot(Arc<Pools>, String);
impl Drop for Slot {
    fn drop(&mut self) {
        let mut r = lock(&self.0.running);
        if let Some(n) = r.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                r.remove(&self.1);
            }
        }
    }
}

pub struct Outcome {
    /// "Unhandled" when the function failed.
    pub error: Option<&'static str>,
    pub kind: Option<String>,
    pub body: Body,
    /// The last 4 KB it printed.
    pub tail: String,
    pub request_id: String,
}

impl Outcome {
    pub async fn bytes(self) -> Bytes {
        axum::body::to_bytes(self.body, usize::MAX).await.unwrap_or_default()
    }
}

#[derive(Default)]
pub struct Options {
    pub request_id: Option<String>,
    pub trace: Option<String>,
    pub context: Option<String>,
    pub tail: bool,
    pub stream: bool,
}

async fn runtime_api(State(env): State<Weak<Env>>, req: Request<Body>) -> Response<Body> {
    let text = |status: u16, body: &str| Response::builder().status(status).header("content-type", "application/json").body(Body::from(body.to_string())).unwrap();
    let Some(env) = env.upgrade() else { return text(410, "{}") };
    let path = req.uri().path().to_string();
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    match parts[..] {
        ["2018-06-01", "runtime", "invocation", "next"] => {
            let job = env.queue.lock().await.recv().await;
            let Some(job) = job else { return text(410, "{}") };
            *lock(&env.now) = Some((job.id.clone(), job.reply));
            let _ = job.taken.send(());
            let mut r = Response::builder().header("content-type", "application/json").header("lambda-runtime-aws-request-id", job.id);
            for (k, v) in job.headers {
                r = r.header(k, v);
            }
            r.body(Body::from(job.payload)).unwrap_or_else(|_| text(500, "{}"))
        }
        ["2018-06-01", "runtime", "invocation", id, how @ ("response" | "error")] => {
            let Some((_, reply)) = lock(&env.now).take_if(|n| n.0 == id) else {
                return text(400, r#"{"errorMessage":"Invalid request ID","errorType":"InvalidRequestID"}"#);
            };
            let kind = req.headers().get("content-type").and_then(|v| v.to_str().ok()).map(String::from);
            let mut body = req.into_body().into_data_stream();
            if how == "error" {
                let mut all = vec![];
                while let Some(Ok(b)) = body.next().await {
                    all.extend_from_slice(&b);
                }
                let _ = reply.send(Answer::Failed(all.into()));
            } else {
                let (to, from) = mpsc::channel(16);
                let _ = reply.send(Answer::Done { kind, body: from });
                while let Some(Ok(b)) = body.next().await {
                    if to.send(b).await.is_err() {
                        break;
                    }
                }
            }
            text(202, r#"{"status":"OK"}"#)
        }
        ["2018-06-01", "runtime", "init", "error"] => {
            let b = axum::body::to_bytes(req.into_body(), 1 << 20).await.unwrap_or_default();
            *lock(&env.init_error) = Some(b);
            env.died.notify_waiters();
            text(202, r#"{"status":"OK"}"#)
        }
        _ => text(404, "{}"),
    }
}

/// What is needed to wrap up a call.
struct Done {
    env: Arc<Env>,
    key: String,
    slot: Slot,
    settled: tokio::sync::OwnedMutexGuard<()>,
    id: String,
    json_logs: bool,
    memory: i64,
    began: Instant,
    init: Option<Duration>,
    begun: f64,
    /// The trace, and the segments of the service and of the function itself.
    trace: Option<(Trace, (String, String))>,
    name: Value,
    arn: String,
}

/// A line the service writes itself, as text or as JSON.
fn platform(json: bool, kind: &str, record: Value, text: String) -> String {
    if json { json!({"time": iso(now_ms()), "type": format!("platform.{kind}"), "record": record}).to_string() } else { text }
}

fn failure(kind: &str, message: String) -> Bytes {
    json!({"errorType": kind, "errorMessage": message}).to_string().into()
}

/// Loaded before every Node.js function. It makes two things work that need AWS's own network:
/// SDKs put the bucket in front of the host name, and answers to CloudFormation always go over HTTPS.
const HELP: &str = r#"const dns = require('dns'), http = require('http'), https = require('https');
const { hostname: name, port } = new URL('http://' + process.env.STUNTSTACK_HOST);
const lookup = dns.lookup, find = dns.promises.lookup;
const real = host => typeof host === 'string' && host.endsWith('.' + name) ? name : host;
dns.lookup = (host, ...rest) => lookup(real(host), ...rest);
dns.promises.lookup = (host, ...rest) => find(real(host), ...rest);
const request = https.request;
https.request = function (a, b, c) {
  const from = typeof a === 'string' || a instanceof URL ? new URL(a) : null;
  const o = from ? (b && typeof b === 'object' ? b : {}) : a || {};
  const to = o.hostname || (o.host || '').split(':')[0] || (from && from.hostname);
  const path = o.path || (from ? from.pathname + from.search : '/');
  if (to !== name || !path.startsWith('/_cfn-response/')) return request.apply(this, arguments);
  const { agent, protocol, host, ...rest } = o;
  return http.request({ ...rest, hostname: name, port, path }, typeof b === 'function' ? b : c);
};
require('module').syncBuiltinESMExports();
"#;

impl Lambda {
    /// Runs a published version or the latest code, and returns what it answered.
    pub(super) async fn run(self: &Arc<Self>, f: &Value, version: &Value, arn: &str, payload: Bytes, o: Options) -> Result<Outcome> {
        let c = &version["config"];
        let unqualified = f["arn"].as_str().unwrap_or("").to_string();
        let slot = {
            let mut r = lock(&self.pools.running);
            let (here, all) = (r.get(&unqualified).copied().unwrap_or(0), r.values().sum::<usize>());
            let reserved = f["concurrency"].as_u64();
            if reserved.is_some_and(|n| here as u64 >= n) || all >= MAX_RUNNING {
                return Err(AwsError::new(429, "TooManyRequestsException", if reserved.is_some() { "Rate Exceeded.".to_string() } else { format!("Rate Exceeded: {MAX_RUNNING} functions are already running, the most this emulator allows") }));
            }
            *r.entry(unqualified.clone()).or_default() += 1;
            Slot(self.pools.clone(), unqualified)
        };
        let key = format!("{} {}", c["FunctionArn"].as_str().unwrap_or(""), version["rev"].as_str().unwrap_or(""));
        let ready = loop {
            let e = lock(&self.pools.idle).get_mut(&key).and_then(Vec::pop);
            match e {
                Some(e) if e.dead.load(SeqCst) => self.discard(&e).await,
                e => break e,
            }
        };
        let env = match ready {
            Some(e) => e,
            None => self.start(f, version).await?,
        };
        let settled = env.settle.clone().lock_owned().await;
        let id = o.request_id.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        lock(&env.lines).0.clear();
        let shown = c["Version"].as_str().unwrap_or("$LATEST").to_string();
        let json_logs = c["LoggingConfig"]["LogFormat"] == "JSON";
        env.say(platform(json_logs, "start", json!({"requestId": id, "version": shown}), format!("START RequestId: {id} Version: {shown}")));

        let limit = Duration::from_secs(c["Timeout"].as_u64().unwrap_or(3));
        // Without active tracing, only calls that are already part of a trace are recorded.
        let trace = Trace::read(o.trace.as_deref(), c["TracingConfig"]["Mode"] == "Active");
        let segments = (new_id(), new_id());
        let mut headers = vec![("lambda-runtime-deadline-ms", String::new()), ("lambda-runtime-invoked-function-arn", arn.to_string()), ("lambda-runtime-trace-id", trace.header(&segments.1))];
        if let Some(x) = o.context {
            headers.push(("lambda-runtime-client-context", x));
        }
        headers[0].1 = (now_ms() + limit.as_millis() as i64).to_string();
        let (taken, on_taken) = oneshot::channel();
        let (reply, mut on_reply) = oneshot::channel();
        let _ = env.jobs.send(Job { id: id.clone(), payload, headers, taken, reply }).await;

        // The clock starts once the function has loaded and asks for work.
        let died = env.died.notified();
        tokio::pin!(died);
        died.as_mut().enable();
        let loaded = if env.dead.load(SeqCst) || lock(&env.init_error).is_some() { false } else {
            tokio::select! { biased; r = on_taken => r.is_ok(), _ = died.as_mut() => false, _ = tokio::time::sleep(INIT_LIMIT) => false }
        };
        let init = env.fresh.swap(false, SeqCst).then(|| env.started.elapsed());
        let began = Instant::now();
        let mut healthy = loaded;
        let result = if !loaded {
            let e = lock(&env.init_error).clone();
            Answer::Failed(match e {
                Some(e) => e,
                None if env.dead.load(SeqCst) => self.exit_reason(&env, &id).await,
                None => failure("Sandbox.Timedout", format!("RequestId: {id} Error: The function did not finish loading within {} seconds", INIT_LIMIT.as_secs())),
            })
        } else {
            tokio::select! {
                biased;
                r = &mut on_reply => match r {
                    Ok(a) => a,
                    Err(_) => { healthy = false; Answer::Failed(failure("Runtime.ExitError", format!("RequestId: {id} Error: Runtime exited without providing a reason"))) }
                },
                _ = died.as_mut() => { healthy = false; Answer::Failed(self.exit_reason(&env, &id).await) }
                _ = tokio::time::sleep(limit) => {
                    healthy = false;
                    let m = format!("Task timed out after {:.2} seconds", limit.as_secs_f64());
                    env.say(format!("{} {id} {m}\n", iso(now_ms())));
                    Answer::Failed(failure("Sandbox.Timedout", format!("RequestId: {id} Error: {m}")))
                }
            }
        };
        let me = self.clone();
        let done = Done { env: env.clone(), key, slot, settled, id: id.clone(), json_logs, memory: c["MemorySize"].as_i64().unwrap_or(128), began, init, begun: now_ms() as f64 / 1000.0, trace: trace.sampled.then_some((trace, segments)), name: f["name"].clone(), arn: arn.to_string() };
        let (error, kind, body) = match result {
            Answer::Failed(body) => {
                let finish = tokio::spawn(me.finish(done, healthy, true));
                if o.tail {
                    let _ = finish.await;
                }
                (Some("Unhandled"), Some("application/json".into()), body.into())
            }
            // The pieces are passed on as they come, still within the time limit.
            Answer::Done { kind, body: mut from } if o.stream => {
                let (to, mut out) = mpsc::channel::<Bytes>(16);
                tokio::spawn(async move {
                    let pass = async { while let Some(b) = from.recv().await { let _ = to.send(b).await; } };
                    let healthy = tokio::time::timeout(limit.saturating_sub(began.elapsed()), pass).await.is_ok();
                    drop(to);
                    me.finish(done, healthy, !healthy).await;
                });
                let first = out.recv().await;
                let rest = futures_util::stream::unfold(out, |mut b| async { b.recv().await.map(|x| (x, b)) });
                (None, kind, Body::from_stream(futures_util::stream::iter(first).chain(rest).map(Ok::<_, std::io::Error>)))
            }
            Answer::Done { kind, body: mut from } => {
                let mut all = vec![];
                let read = async { while let Some(b) = from.recv().await { if all.len() <= MAX_REPLY { all.extend_from_slice(&b); } } };
                let in_time = tokio::time::timeout(limit.saturating_sub(began.elapsed()), read).await.is_ok();
                let finish = tokio::spawn(me.finish(done, in_time, !in_time));
                if o.tail {
                    let _ = finish.await;
                }
                if !in_time {
                    (Some("Unhandled"), Some("application/json".into()), failure("Sandbox.Timedout", format!("RequestId: {id} Error: Task timed out after {:.2} seconds", limit.as_secs_f64())).into())
                } else if all.len() > MAX_REPLY {
                    (Some("Unhandled"), Some("application/json".into()), failure("Function.ResponseSizeTooLarge", "Response payload size exceeded maximum allowed payload size (6291556 bytes).".into()).into())
                } else {
                    (None, kind, all.into())
                }
            }
        };
        let mut tail = String::new();
        if o.tail {
            tail = lock(&env.lines).0.join("\n") + "\n";
            let mut from = tail.len().saturating_sub(4096);
            while !tail.is_char_boundary(from) {
                from += 1;
            }
            tail = tail[from..].to_string();
        }
        Ok(Outcome { error, kind, body, tail, request_id: id })
    }

    /// Writes the closing log lines, and makes the container ready for the next call.
    async fn finish(self: Arc<Self>, d: Done, healthy: bool, failed: bool) {
        let ms = d.began.elapsed().as_secs_f64() * 1000.0;
        if let Some((t, (service, function))) = &d.trace {
            let end = now_ms() as f64 / 1000.0;
            let start = (end - ms / 1000.0).min(d.begun);
            let mut a = json!({"trace_id": t.root, "id": service, "name": d.name, "origin": "AWS::Lambda", "start_time": start, "end_time": end, "aws": {"request_id": d.id}, "http": {"response": {"status": 200}}, "resource_arn": d.arn});
            if let Some(p) = &t.parent {
                a["parent_id"] = json!(p);
            }
            let mut b = json!({"trace_id": t.root, "id": function, "parent_id": service, "name": d.name, "origin": "AWS::Lambda::Function", "start_time": start, "end_time": end, "aws": {"function_arn": d.arn, "request_id": d.id}});
            if failed {
                (a["fault"], b["fault"]) = (json!(true), json!(true));
            }
            self.xray.put(a);
            self.xray.put(b);
        }
        let retired = lock(&self.pools.retired).contains(&d.key);
        if healthy && !retired {
            // It can take the next call at once; that call waits for the lines below.
            lock(&self.pools.idle).entry(d.key.clone()).or_default().push(d.env.clone());
        }
        drop(d.slot);
        // Output arrives a moment after the reply. Wait until it goes quiet.
        let begun = Instant::now();
        loop {
            let quiet = lock(&d.env.lines).1.elapsed();
            if (quiet > Duration::from_millis(25) && begun.elapsed() > Duration::from_millis(25)) || begun.elapsed() > Duration::from_millis(300) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let (id, memory) = (&d.id, d.memory);
        let first = d.init.map_or(String::new(), |i| format!("Init Duration: {:.2} ms\t", i.as_secs_f64() * 1000.0));
        d.env.say(platform(d.json_logs, "runtimeDone", json!({"requestId": id, "status": if healthy { "success" } else { "error" }}), format!("END RequestId: {id}")));
        d.env.say(platform(d.json_logs, "report", json!({"requestId": id, "metrics": {"durationMs": ms, "billedDurationMs": ms.ceil(), "memorySizeMB": memory}}), format!("REPORT RequestId: {id}\tDuration: {ms:.2} ms\tBilled Duration: {:.0} ms\tMemory Size: {memory} MB\t{first}", ms.ceil())));
        d.env.used.store(now_ms(), SeqCst);
        drop(d.settled);
        if !healthy || retired {
            self.discard(&d.env).await;
        }
    }

    async fn exit_reason(&self, env: &Env, id: &str) -> Bytes {
        let _ = tokio::time::timeout(Duration::from_secs(2), self.containers.docker.wait(&env.container)).await;
        let state = self.containers.docker.inspect(&env.container).await.map(|v| v["State"].clone()).unwrap_or_default();
        if state["OOMKilled"] == true || state["ExitCode"] == 137 {
            return failure("Runtime.OutOfMemory", format!("RequestId: {id} Error: Runtime exited with error: signal: killed"));
        }
        match state["ExitCode"].as_i64() {
            Some(n) if n != 0 => failure("Runtime.ExitError", format!("RequestId: {id} Error: Runtime exited with error: exit status {n}")),
            _ => failure("Runtime.ExitError", format!("RequestId: {id} Error: Runtime exited without providing a reason")),
        }
    }

    async fn discard(&self, e: &Arc<Env>) {
        e.dead.store(true, SeqCst);
        let _ = self.containers.docker.remove(&e.container).await;
        if let Some(s) = lock(&e.server).take() {
            s.abort();
        }
    }

    /// Lets go of containers that run code which has been replaced or deleted.
    pub(super) fn retire(self: &Arc<Self>, arn: &str, rev: &str) {
        let key = format!("{arn} {rev}");
        lock(&self.pools.retired).insert(key.clone());
        let old = lock(&self.pools.idle).remove(&key).unwrap_or_default();
        let me = self.clone();
        tokio::spawn(async move {
            for e in old {
                drop(e.settle.clone().lock_owned().await);
                me.discard(&e).await;
            }
        });
    }

    /// Removes containers nobody has used for a while.
    pub(super) async fn tidy(&self) {
        let old: Vec<_> = {
            let mut idle = lock(&self.pools.idle);
            let old = idle.values_mut().flat_map(|v| v.extract_if(.., |e| e.dead.load(SeqCst) || now_ms() - e.used.load(SeqCst) > IDLE_LIMIT)).collect();
            idle.retain(|_, v| !v.is_empty());
            old
        };
        for e in old {
            self.discard(&e).await;
        }
    }

    /// How many containers each function has: running, and waiting for work.
    pub fn containers_of(&self, arn: &str) -> Value {
        let idle: usize = lock(&self.pools.idle).iter().filter(|(k, _)| k.split(' ').next().is_some_and(|a| a == arn || a.strip_prefix(arn).is_some_and(|r| r.starts_with(':')))).map(|(_, v)| v.len()).sum();
        json!({"running": lock(&self.pools.running).get(arn).copied().unwrap_or(0), "idle": idle})
    }

    /// The image a function runs in, downloaded if necessary.
    pub(super) async fn image(&self, version: &Value) -> std::result::Result<String, String> {
        let c = &version["config"];
        let image = match version["code"]["image"].as_str() {
            Some(i) => {
                let arch = version["asked_arch"].as_str().map(|a| if a == "arm64" { "arm64" } else { "amd64" });
                match self.containers.private_image(i, arch).await? { Some(i) => return Ok(i), None => i.to_string() }
            }
            None => base_image(c["Runtime"].as_str().unwrap_or("")).ok_or("This runtime is not supported")?,
        };
        // Functions that never asked for a processor type run on this computer's own, which is much faster.
        let arch = version["asked_arch"].as_str().map(|a| if a == "arm64" { "arm64" } else { "amd64" });
        self.containers.docker.ensure_platform(&image, arch).await?;
        Ok(image)
    }

    async fn start(self: &Arc<Self>, f: &Value, version: &Value) -> Result<Arc<Env>> {
        let c = &version["config"];
        let broken = |e: String| AwsError::new(502, "EC2UnexpectedException", e);
        let image = self.image(version).await.map_err(|e| AwsError::new(502, "InvalidRuntimeException", e))?;
        let (region, account, name) = (f["region"].as_str().unwrap_or(""), f["account"].as_str().unwrap_or(""), f["name"].as_str().unwrap_or(""));
        let link = self.containers.link().await.map_err(broken)?;
        let listener = tokio::net::TcpListener::bind((if link.network.is_some() { "0.0.0.0" } else { "127.0.0.1" }, 0)).await?;
        let port = listener.local_addr()?.port();
        let day = iso(now_ms());
        let shown = c["Version"].as_str().unwrap_or("$LATEST");
        let stream = format!("{}/[{shown}]{}", day[..10].replace('-', "/"), uuid::Uuid::new_v4().simple());
        let group = c["LoggingConfig"]["LogGroup"].as_str().map_or(format!("/aws/lambda/{name}"), String::from);
        let memory = c["MemorySize"].as_i64().unwrap_or(128);

        // The function gets credentials for its own role.
        let role = c["Role"].as_str().unwrap_or("");
        let who = format!("arn:aws:sts::{account}:assumed-role/{}/{name}", role.rsplit('/').next().unwrap_or(""));
        let keys = sts::credentials(&self.kv, account, &who, &format!("AROALOCAL:{name}"), 12 * 3600)?;
        let mut env = std::collections::BTreeMap::from([
            ("AWS_LAMBDA_RUNTIME_API".to_string(), format!("{}:{port}", link.host)),
            ("AWS_ENDPOINT_URL".into(), format!("http://{}:{}", link.host, self.containers.port)),
            ("BEDROCK_AGENTCORE_DP_ENDPOINT".into(), format!("http://{}:{}", link.host, self.containers.port)),
            ("BEDROCK_AGENTCORE_CP_ENDPOINT".into(), format!("http://{}:{}", link.host, self.containers.port)),
            ("AWS_REGION".into(), region.into()),
            ("AWS_DEFAULT_REGION".into(), region.into()),
            ("AWS_ACCESS_KEY_ID".into(), keys["AccessKeyId"].as_str().unwrap_or("").into()),
            ("AWS_SECRET_ACCESS_KEY".into(), keys["SecretAccessKey"].as_str().unwrap_or("").into()),
            ("AWS_SESSION_TOKEN".into(), keys["SessionToken"].as_str().unwrap_or("").into()),
            ("AWS_LAMBDA_FUNCTION_NAME".into(), name.into()),
            ("AWS_LAMBDA_FUNCTION_VERSION".into(), shown.into()),
            ("AWS_LAMBDA_FUNCTION_MEMORY_SIZE".into(), memory.to_string()),
            ("AWS_LAMBDA_LOG_GROUP_NAME".into(), group.clone()),
            ("AWS_LAMBDA_LOG_STREAM_NAME".into(), stream.clone()),
            ("AWS_LAMBDA_INITIALIZATION_TYPE".into(), "on-demand".into()),
            ("LAMBDA_TASK_ROOT".into(), "/var/task".into()),
            ("LAMBDA_RUNTIME_DIR".into(), "/var/runtime".into()),
            ("TZ".into(), ":UTC".into()),
            ("AWS_XRAY_CONTEXT_MISSING".into(), "LOG_ERROR".into()),
            ("AWS_XRAY_DAEMON_ADDRESS".into(), format!("{}:{}", link.host, self.containers.xray_port)),
        ]);
        if version["code"]["image"].is_null() {
            env.insert("_HANDLER".into(), c["Handler"].as_str().unwrap_or("").into());
        }
        if c["LoggingConfig"]["LogFormat"] == "JSON" {
            env.insert("AWS_LAMBDA_LOG_FORMAT".into(), "JSON".into());
            env.insert("AWS_LAMBDA_LOG_LEVEL".into(), c["LoggingConfig"]["ApplicationLogLevel"].as_str().unwrap_or("INFO").into());
        }
        for (k, v) in c["Environment"]["Variables"].as_object().into_iter().flatten() {
            env.insert(k.clone(), link.local(v.as_str().unwrap_or("")));
        }
        let node = c["Runtime"].as_str().is_some_and(|r| r.starts_with("nodejs"));
        if node {
            let mine = env.get("NODE_OPTIONS").cloned().unwrap_or_default();
            env.insert("NODE_OPTIONS".into(), format!("--require /opt/stuntstack.cjs {mine}").trim().into());
            env.insert("STUNTSTACK_HOST".into(), format!("{}:{}", link.host, self.containers.port));
        }
        let mut host = link.settings;
        host["Memory"] = json!(memory << 20);
        host["MemorySwap"] = json!(memory << 20);
        let mut spec = json!({"Image": image, "Env": env.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>(), "Labels": self.containers.labels("function", name), "HostConfig": host});
        let custom = c["Runtime"].as_str().is_some_and(|r| r.starts_with("provided"));
        if version["code"]["image"].is_null() {
            spec["Cmd"] = json!([c["Handler"]]);
            if custom {
                spec["Entrypoint"] = json!(["/bin/sh", "-c", "for b in /var/runtime/bootstrap /var/task/bootstrap /opt/bootstrap; do if [ -f \"$b\" ]; then exec \"$b\"; fi; done; echo \"Couldn't find valid bootstrap(s): [/var/task/bootstrap /opt/bootstrap]\"; exit 127"]);
            }
        } else {
            let i = &c["ImageConfigResponse"]["ImageConfig"];
            for (to, from) in [("Entrypoint", "EntryPoint"), ("Cmd", "Command"), ("WorkingDir", "WorkingDirectory")] {
                if !i[from].is_null() {
                    spec[to] = i[from].clone();
                }
            }
        }
        let docker = &self.containers.docker;
        let started = Instant::now();
        let container = docker.create(spec).await.map_err(broken)?;
        let prepare = async {
            let mut parts = vec![];
            for l in version["layers"].as_array().into_iter().flatten() {
                parts.push((l.as_str().unwrap_or("").to_string(), "opt"));
            }
            if let Some(z) = version["code"]["zip"].as_str() {
                parts.push((z.to_string(), "var/task"));
            }
            if !parts.is_empty() {
                let folder = self.folder.clone();
                let tar = tokio::task::spawn_blocking(move || unpack(&folder, &parts)).await.map_err(|e| e.to_string())??;
                docker.unpack(&container, "/", tar).await?;
            }
            if node {
                let mut tar = tar::Builder::new(vec![]);
                let mut h = tar::Header::new_gnu();
                h.set_mode(0o644);
                h.set_size(HELP.len() as u64);
                tar.append_data(&mut h, "opt/stuntstack.cjs", HELP.as_bytes()).map_err(|e| e.to_string())?;
                docker.unpack(&container, "/", tar.into_inner().map_err(|e| e.to_string())?).await?;
            }
            docker.start(&container).await
        };
        if let Err(e) = prepare.await {
            let _ = docker.remove(&container).await;
            return Err(AwsError::new(502, "InvalidRuntimeException", format!("The function could not be started: {e}")));
        }

        let (jobs, queue) = mpsc::channel(1);
        let (out, mut from) = mpsc::unbounded_channel::<String>();
        let env = Arc::new(Env {
            container, log: (region.into(), account.into(), group, stream), jobs, queue: tokio::sync::Mutex::new(queue), now: Mutex::default(), out, lines: Mutex::new((vec![], started)), settle: Arc::default(),
            init_error: Mutex::default(), dead: false.into(), died: Notify::new(), used: now_ms().into(), server: Mutex::default(), started, fresh: true.into(),
        });
        let router = Router::new().fallback(runtime_api).with_state(Arc::downgrade(&env));
        *lock(&env.server) = Some(tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        }));
        // Lines are saved in small groups by one task, in order.
        let (logs, at) = (self.logs.clone(), env.log.clone());
        tokio::spawn(async move {
            let mut some = vec![];
            while from.recv_many(&mut some, 500).await > 0 {
                let lines: Vec<_> = some.drain(..).map(|l| (now_ms(), l)).collect();
                tokio::task::block_in_place(|| logs.write(&at.0, &at.1, &at.2, &at.3, &lines));
            }
        });
        let (me, weak) = (self.clone(), Arc::downgrade(&env));
        let container = env.container.clone();
        tokio::spawn(async move {
            let w = weak.clone();
            let _ = me.containers.docker.follow(&container, move |l| if let Some(e) = w.upgrade() { e.say(l) }).await;
            if let Some(e) = weak.upgrade() {
                e.dead.store(true, SeqCst);
                e.died.notify_waiters();
            }
        });
        Ok(env)
    }
}

impl Env {
    fn say(&self, line: String) {
        let mut l = lock(&self.lines);
        l.0.push(line.clone());
        l.1 = Instant::now();
        let _ = self.out.send(line);
    }
}

/// Turns zip files into one tar file that Docker can unpack.
fn unpack(folder: &std::path::Path, parts: &[(String, &str)]) -> std::result::Result<Vec<u8>, String> {
    let mut tar = tar::Builder::new(vec![]);
    let mut made = HashSet::new();
    for (sha, to) in parts {
        let file = std::fs::File::open(folder.join(format!("{sha}.zip"))).map_err(|e| format!("the code is missing: {e}"))?;
        let mut zip = zip::ZipArchive::new(std::io::BufReader::new(file)).map_err(|e| e.to_string())?;
        for i in 0..zip.len() {
            let mut f = zip.by_index(i).map_err(|e| e.to_string())?;
            // Names that would land outside the folder are skipped.
            let Some(name) = f.enclosed_name() else { continue };
            let path = std::path::Path::new(to).join(name);
            let mut h = tar::Header::new_gnu();
            let mode = f.unix_mode().unwrap_or(0);
            h.set_mtime(1);
            if f.is_dir() {
                if made.insert(path.clone()) {
                    h.set_entry_type(tar::EntryType::Directory);
                    h.set_mode(0o755);
                    h.set_size(0);
                    tar.append_data(&mut h, &path, std::io::empty()).map_err(|e| e.to_string())?;
                }
            } else if mode & 0o170000 == 0o120000 {
                let mut target = String::new();
                f.read_to_string(&mut target).map_err(|e| e.to_string())?;
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_mode(0o777);
                h.set_size(0);
                tar.append_link(&mut h, &path, target).map_err(|e| e.to_string())?;
            } else {
                // Functions run as another user on AWS, so files there must be readable by all.
                h.set_mode(if mode & 0o777 == 0 { 0o644 } else { mode & 0o777 | 0o444 });
                h.set_size(f.size());
                tar.append_data(&mut h, &path, &mut f).map_err(|e| e.to_string())?;
            }
        }
    }
    tar.into_inner().map_err(|e| e.to_string())
}
