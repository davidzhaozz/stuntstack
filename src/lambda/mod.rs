//! Lambda: functions, versions, aliases, layers, triggers and addresses.
mod run;
mod sources;

use crate::{
    Scope, containers::Containers, dynamo::Dynamo, error::{AwsError, Result}, eventstream, httpevent, kv::Kv, logs::Logs, pattern, s3::store::Store,
    secrets::pick, targets::{Extra, Targets}, util::{iso, now_ms, url_decode}, xray::Xray,
};
use axum::{body::{Body, to_bytes}, http::{HeaderMap, Method, Request, Response}};
use base64::{Engine, prelude::BASE64_STANDARD as B64};
use bytes::Bytes;
use futures_util::StreamExt;
pub use run::{Options, Outcome};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{io::Read as _, path::{Path, PathBuf}, sync::{Arc, Mutex}, time::Duration};

const FUNCTION: &str = "lambda-function";
const LAYER: &str = "lambda-layer";
const SOURCE: &str = "lambda-source";
/// Settings that would change how a function behaves, but are not supported.
const UNSUPPORTED: &[&str] = &["FileSystemConfigs", "CapacityProviderConfig", "DurableConfig", "CodeSigningConfigArn", "TenancyConfig"];

pub struct Lambda {
    kv: Arc<Kv>,
    s3: Arc<Store>,
    logs: Arc<Logs>,
    dynamo: Arc<Dynamo>,
    targets: Arc<Targets>,
    containers: Arc<Containers>,
    xray: Arc<Xray>,
    /// Where code is kept, named by its hash.
    folder: PathBuf,
    pools: Arc<run::Pools>,
    lock: Mutex<()>,
    /// The address clients use, such as http://localhost:4566.
    base: String,
}

fn bad(m: impl Into<String>) -> AwsError {
    AwsError::new(400, "InvalidParameterValueException", m)
}
fn missing(what: &str) -> AwsError {
    AwsError::new(404, "ResourceNotFoundException", what)
}
fn conflict(m: impl Into<String>) -> AwsError {
    AwsError::new(409, "ResourceConflictException", m)
}
fn need<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().filter(|s| !s.is_empty()).ok_or_else(|| bad(format!("{k} must be given")))
}
fn reply(status: u16, v: Value) -> Result<Response<Body>> {
    let r = Response::builder().status(status).header("content-type", "application/json");
    Ok(r.body(if status == 204 { Body::empty() } else { Body::from(v.to_string()) }).unwrap())
}
fn stamp() -> String {
    iso(now_ms()).replace('Z', "+0000")
}

/// AWS's public image for a runtime.
fn base_image(runtime: &str) -> Option<String> {
    let split = runtime.find(|c: char| c.is_ascii_digit());
    let (name, version) = match runtime.strip_prefix("provided.") {
        Some(v) => ("provided", v),
        None => runtime.split_at(split?),
    };
    let known = match name {
        "python" => version.starts_with("3."),
        "nodejs" => version.ends_with(".x"),
        "java" | "dotnet" | "ruby" => true,
        "provided" => version.starts_with("al2"),
        _ => false,
    };
    known.then(|| format!("public.ecr.aws/lambda/{name}:{}", version.trim_end_matches(".x")))
}

/// Function name and qualifier, from a name, a partial ARN or a whole ARN.
fn parse_name(id: &str) -> (String, Option<String>, Option<(String, String)>) {
    let parts: Vec<&str> = id.split(':').collect();
    let own = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let (place, rest) = match parts.iter().position(|p| *p == "function") {
        Some(i) => ((i >= 5).then(|| (parts[3].to_string(), parts[4].to_string())), own(&parts[i + 1..])),
        None => (None, own(&parts)),
    };
    (rest.first().cloned().unwrap_or_default(), rest.get(1).cloned(), place)
}

impl Lambda {
    #[allow(clippy::too_many_arguments)]
    pub fn new(data_dir: &Path, kv: Arc<Kv>, s3: Arc<Store>, logs: Arc<Logs>, dynamo: Arc<Dynamo>, targets: Arc<Targets>, containers: Arc<Containers>, xray: Arc<Xray>, base: String) -> Result<Arc<Lambda>> {
        let folder = data_dir.join("lambda");
        std::fs::create_dir_all(&folder)?;
        // Removes code that no function, version or layer uses any more.
        let used = [kv.list(FUNCTION)?, kv.list(LAYER)?].concat().iter().map(Value::to_string).collect::<String>();
        for f in std::fs::read_dir(&folder)?.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            if name.ends_with(".part") || name.strip_suffix(".zip").is_some_and(|n| n.len() == 64 && !used.contains(n)) {
                let _ = std::fs::remove_file(f.path());
            }
        }
        Ok(Arc::new(Lambda { kv, s3, logs, dynamo, targets, containers, xray, folder, pools: Arc::default(), lock: Mutex::default(), base }))
    }

    pub async fn watch(self: Arc<Self>) {
        tokio::spawn(self.clone().poll_sources());
        for f in self.kv.list(FUNCTION).unwrap_or_default() {
            if f["latest"]["config"]["State"] == "Pending" {
                self.prepare(f["arn"].as_str().unwrap_or("").into());
            }
        }
        loop {
            tokio::time::sleep(Duration::from_secs(10)).await;
            self.tidy().await;
        }
    }

    // ---- finding things ----

    fn arn(scope: &Scope, name: &str) -> String {
        format!("arn:aws:lambda:{}:{}:function:{name}", scope.region, scope.account())
    }

    fn find(&self, id: &str, scope: &Scope) -> Result<(Value, Option<String>)> {
        let (name, qualifier, place) = parse_name(id);
        let arn = place.map_or_else(|| Self::arn(scope, &name), |(r, a)| format!("arn:aws:lambda:{r}:{a}:function:{name}"));
        let f = self.kv.get(FUNCTION, &arn)?.ok_or_else(|| missing(&format!("Function not found: {arn}{}", qualifier.as_ref().map_or(String::new(), |q| format!(":{q}")))))?;
        Ok((f, qualifier))
    }

    pub fn exists(&self, arn: &str) -> bool {
        self.find(arn, &Scope::new("", "us-east-1", "lambda")).is_ok_and(|(f, q)| Self::version(&f, q.as_deref()).is_ok())
    }

    /// The version a qualifier leads to. Aliases may send a share of calls to a second version.
    fn version(f: &Value, qualifier: Option<&str>) -> Result<Value> {
        let gone = |q: &str| missing(&format!("Function not found: {}:{q}", f["arn"].as_str().unwrap_or("")));
        let number = |v: &str| if v == "$LATEST" { Ok(f["latest"].clone()) } else { Some(&f["versions"][v]).filter(|v| !v.is_null()).cloned().ok_or_else(|| gone(v)) };
        let q = qualifier.unwrap_or("$LATEST");
        let a = &f["aliases"][q];
        if a.is_null() {
            return number(q);
        }
        let mut to = a["FunctionVersion"].as_str().unwrap_or("");
        if let Some((v, w)) = a["RoutingConfig"]["AdditionalVersionWeights"].as_object().and_then(|w| w.iter().next()) {
            let roll = uuid::Uuid::new_v4().as_u128() % 10_000;
            if (roll as f64) < w.as_f64().unwrap_or(0.0) * 10_000.0 {
                to = v;
            }
        }
        number(to)
    }

    fn save(&self, f: &Value) -> Result<()> {
        self.kv.put(FUNCTION, f["arn"].as_str().unwrap_or(""), f)
    }

    // ---- running ----

    /// Runs a function and waits for its answer.
    pub async fn invoke(self: &Arc<Self>, arn: &str, payload: Bytes, o: Options) -> Result<Outcome> {
        let scope = Scope::new("", "us-east-1", "lambda");
        let (f, q) = self.find(arn, &scope)?;
        let v = Self::version(&f, q.as_deref())?;
        if v["config"]["State"] == "Failed" {
            return Err(AwsError::new(502, "InvalidRuntimeException", v["config"]["StateReason"].as_str().unwrap_or("")));
        }
        let shown = format!("{}{}", f["arn"].as_str().unwrap_or(""), q.map_or(String::new(), |q| format!(":{q}")));
        let me = self.clone();
        // It keeps running if whoever asked goes away.
        tokio::spawn(async move { me.run(&f, &v, &shown, payload, o).await }).await?
    }

    /// Queues a call: retries it when it fails, then reports where it was told to.
    pub fn later(self: &Arc<Self>, arn: &str, payload: Bytes) -> Result<String> {
        let (f, q) = self.find(arn, &Scope::new("", "us-east-1", "lambda"))?;
        let v = Self::version(&f, q.as_deref())?;
        let settings = f["invoke"][q.as_deref().unwrap_or("$LATEST")].clone();
        let retries = settings["MaximumRetryAttempts"].as_u64().unwrap_or(2);
        let longest = settings["MaximumEventAgeInSeconds"].as_i64().unwrap_or(21600) * 1000;
        let id = uuid::Uuid::new_v4().to_string();
        let (me, arn, request, begun) = (self.clone(), arn.to_string(), id.clone(), now_ms());
        tokio::spawn(async move {
            let mut attempts = 0u64;
            let (why, error, answer) = loop {
                match me.invoke(&arn, payload.clone(), Options { request_id: Some(request.clone()), ..Default::default() }).await {
                    Err(e) if e.code == "TooManyRequestsException" && now_ms() - begun < longest => {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                    Err(e) => break ("RetriesExhausted", Some("Unhandled"), Bytes::from(json!({"errorType": e.code, "errorMessage": e.message}).to_string())),
                    Ok(o) => {
                        attempts += 1;
                        let error = o.error;
                        let body = o.bytes().await;
                        if error.is_none() {
                            break ("Success", None, body);
                        }
                        if attempts > retries {
                            break ("RetriesExhausted", error, body);
                        }
                        if now_ms() - begun > longest {
                            break ("EventAgeExceeded", error, body);
                        }
                        // AWS waits one minute and then two; seconds are enough here.
                        tokio::time::sleep(Duration::from_secs(attempts)).await;
                    }
                }
            };
            let to = &settings["DestinationConfig"][if error.is_some() { "OnFailure" } else { "OnSuccess" }]["Destination"];
            let parse = |b: &Bytes| serde_json::from_slice::<Value>(b).unwrap_or_else(|_| json!(String::from_utf8_lossy(b)));
            if let Some(to) = to.as_str() {
                let mut r = json!({
                    "version": "1.0", "timestamp": iso(now_ms()), "requestContext": {"requestId": request, "functionArn": format!("{}:{}", f["arn"].as_str().unwrap_or(""), q.as_deref().unwrap_or("$LATEST")), "condition": why, "approximateInvokeCount": attempts},
                    "requestPayload": parse(&payload), "responseContext": {"statusCode": 200, "executedVersion": v["config"]["Version"]}, "responsePayload": parse(&answer)
                });
                if let Some(e) = error {
                    r["responseContext"]["functionError"] = json!(e);
                }
                let kind = if error.is_some() { "Lambda Function Invocation Result - Failure" } else { "Lambda Function Invocation Result - Success" };
                if let Err(e) = me.targets.send(to, &r.to_string(), Extra { event: Some(("lambda", kind)), ..Default::default() }) {
                    println!("lambda destination {to} failed: {e}");
                }
            }
            if let (Some(_), Some(q)) = (error, v["config"]["DeadLetterConfig"]["TargetArn"].as_str()) {
                let text = |v: &str| json!({"DataType": "String", "StringValue": v});
                let about = json!({"RequestID": text(&request), "ErrorCode": {"DataType": "Number", "StringValue": "200"}, "ErrorMessage": text(parse(&answer)["errorMessage"].as_str().unwrap_or("").get(..1000).unwrap_or(parse(&answer)["errorMessage"].as_str().unwrap_or("")))});
                if let Err(e) = me.targets.send(q, &String::from_utf8_lossy(&payload), Extra { attributes: Some(&about), ..Default::default() }) {
                    println!("lambda dead-letter queue {q} failed: {e}");
                }
            }
        });
        Ok(id)
    }

    /// Downloads the runtime in the background, then marks the function as ready.
    fn prepare(self: &Arc<Self>, arn: String) {
        let me = self.clone();
        tokio::spawn(async move {
            let Ok(Some(f)) = me.kv.get(FUNCTION, &arn) else { return };
            let result = me.image(&f["latest"]).await;
            let _guard = me.lock.lock().unwrap_or_else(|e| e.into_inner());
            let Ok(Some(mut now)) = me.kv.get(FUNCTION, &arn) else { return };
            let c = &mut now["latest"]["config"];
            match result {
                Ok(_) => {
                    (c["State"], c["LastUpdateStatus"]) = (json!("Active"), json!("Successful"));
                    for k in ["StateReason", "StateReasonCode", "LastUpdateStatusReason", "LastUpdateStatusReasonCode"] {
                        c.as_object_mut().unwrap().shift_remove(k);
                    }
                }
                Err(e) => {
                    (c["State"], c["StateReason"], c["StateReasonCode"]) = (json!("Failed"), json!(e), json!("InvalidImage"));
                    (c["LastUpdateStatus"], c["LastUpdateStatusReason"], c["LastUpdateStatusReasonCode"]) = (json!("Failed"), json!(e), json!("InvalidImage"));
                }
            }
            let _ = me.save(&now);
        });
    }

    // ---- code and settings ----

    /// Stores a zip file and returns its hash and size.
    fn keep(&self, zip: &[u8]) -> Result<(String, String)> {
        let mut z = zip::ZipArchive::new(std::io::Cursor::new(zip)).map_err(|_| bad("Could not unzip uploaded file. Please check your file, then try to upload again."))?;
        // The largest a function and its layers may be, unpacked.
        let mut total = 0;
        for i in 0..z.len() {
            let f = z.by_index(i).map_err(|_| bad("Could not unzip uploaded file. Please check your file, then try to upload again."))?;
            total += std::io::copy(&mut f.take(270 << 20), &mut std::io::sink()).map_err(|_| bad("Could not unzip uploaded file. Please check your file, then try to upload again."))?;
            if total > 262_144_000 {
                return Err(bad("Unzipped size must be smaller than 262144000 bytes"));
            }
        }
        let d = Sha256::digest(zip);
        let name = hex::encode(d);
        let to = self.folder.join(format!("{name}.zip"));
        if !to.exists() {
            let part = self.folder.join(format!("{name}.{}.part", uuid::Uuid::new_v4().simple()));
            std::fs::write(&part, zip)?;
            std::fs::rename(part, to)?;
        }
        Ok((name, B64.encode(d)))
    }

    /// Reads code from a request: a zip file, an S3 object or a container image.
    fn code(&self, input: &Value) -> Result<(Value, String, usize)> {
        if let Some(i) = input["ImageUri"].as_str() {
            return Ok((json!({"image": i}), hex::encode(Sha256::digest(i)), 0));
        }
        let zip = if let Some(z) = input["ZipFile"].as_str() {
            B64.decode(z).map_err(|_| bad("ZipFile is not valid base64"))?
        } else if let (Some(b), Some(k)) = (input["S3Bucket"].as_str(), input["S3Key"].as_str()) {
            let o = self.s3.find(b, k, input["S3ObjectVersion"].as_str()).map_err(|e| bad(format!("Error occurred while GetObject. S3 Error Code: {}. S3 Error Message: {}", e.code, e.message)))?;
            std::fs::read(self.s3.blob_path(&o.blob))?
        } else {
            return Err(bad("Please provide a source for function code."));
        };
        let size = zip.len();
        let (name, sha) = self.keep(&zip)?;
        Ok((json!({"zip": name}), sha, size))
    }

    /// Checks and applies settings from CreateFunction or UpdateFunctionConfiguration.
    fn configure(&self, version: &mut Value, input: &Value, arn: &str, scope: &Scope) -> Result<()> {
        for k in UNSUPPORTED {
            if input[*k].as_array().is_none_or(|a| !a.is_empty()) && !input[*k].is_null() {
                return Err(AwsError::not_implemented(format!("The Lambda setting {k}")));
            }
        }
        if input["SnapStart"]["ApplyOn"].as_str().is_some_and(|a| a != "None") {
            return Err(AwsError::not_implemented("Lambda SnapStart"));
        }
        let range = |k: &str, from: u64, to: u64| -> Result<()> {
            match input[k].as_u64() {
                Some(n) if !(from..=to).contains(&n) => Err(AwsError::new(400, "ValidationException", format!("1 validation error detected: Value '{n}' at '{}{}' failed to satisfy constraint: Member must have value between {from} and {to}", k[..1].to_lowercase(), &k[1..]))),
                _ => Ok(()),
            }
        };
        range("Timeout", 1, 900)?;
        range("MemorySize", 128, 10240)?;
        let image = version["config"]["PackageType"] == "Image";
        if let Some(r) = input["Runtime"].as_str() {
            base_image(r).ok_or_else(|| bad(format!("Value {r} at 'runtime' failed to satisfy constraint: Member must satisfy enum value set: [nodejs, python, java, dotnet, ruby and provided versions] or be a valid ARN")))?;
        }
        if let Some(v) = input["Environment"]["Variables"].as_object() {
            const RESERVED: &[&str] = &["_HANDLER", "_X_AMZN_TRACE_ID", "AWS_DEFAULT_REGION", "AWS_REGION", "AWS_EXECUTION_ENV", "AWS_LAMBDA_FUNCTION_NAME", "AWS_LAMBDA_FUNCTION_MEMORY_SIZE", "AWS_LAMBDA_FUNCTION_VERSION", "AWS_LAMBDA_INITIALIZATION_TYPE", "AWS_LAMBDA_LOG_GROUP_NAME", "AWS_LAMBDA_LOG_STREAM_NAME", "AWS_ACCESS_KEY", "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN", "AWS_LAMBDA_RUNTIME_API", "LAMBDA_TASK_ROOT", "LAMBDA_RUNTIME_DIR"];
            if let Some(k) = v.keys().find(|k| RESERVED.contains(&k.as_str())) {
                return Err(bad(format!("Lambda was unable to configure your environment variables because the environment variables you have provided contains reserved keys that are currently not supported for modification. Reserved keys used in this request: {k}")));
            }
            if v.iter().map(|(k, v)| k.len() + v.as_str().map_or(0, str::len)).sum::<usize>() > 4096 {
                return Err(bad("Lambda was unable to configure your environment variables because the environment variables you have provided exceeded the 4KB limit."));
            }
        }
        if let Some(l) = input["Layers"].as_array() {
            let (mut shown, mut files) = (vec![], vec![]);
            for a in l.iter().filter_map(Value::as_str) {
                let v = self.layer(a, scope)?;
                shown.push(json!({"Arn": a, "CodeSize": v["size"]}));
                files.push(v["zip"].clone());
            }
            version["config"]["Layers"] = json!(shown);
            version["layers"] = json!(files);
        }
        for k in ["Description", "Role", "Timeout", "MemorySize", "Environment", "DeadLetterConfig", "TracingConfig", "EphemeralStorage", "KMSKeyArn"] {
            if !input[k].is_null() {
                version["config"][k] = input[k].clone();
            }
        }
        for k in if image { &[][..] } else { &["Runtime", "Handler"][..] } {
            if !input[*k].is_null() {
                version["config"][*k] = input[*k].clone();
            }
        }
        if let Some(v) = input["VpcConfig"].as_object() {
            let empty = v.get("SubnetIds").and_then(Value::as_array).is_none_or(Vec::is_empty);
            version["config"]["VpcConfig"] = json!({"SubnetIds": v.get("SubnetIds").cloned().unwrap_or(json!([])), "SecurityGroupIds": v.get("SecurityGroupIds").cloned().unwrap_or(json!([])), "VpcId": if empty { "" } else { "vpc-local" }, "Ipv6AllowedForDualStack": false});
        }
        if !input["ImageConfig"].is_null() {
            version["config"]["ImageConfigResponse"] = json!({"ImageConfig": input["ImageConfig"]});
        }
        let name = arn.rsplit(':').next().unwrap_or("");
        let l = &input["LoggingConfig"];
        if !l.is_null() || version["config"]["LoggingConfig"].is_null() {
            let mut out = json!({"LogFormat": l["LogFormat"].as_str().unwrap_or("Text"), "LogGroup": l["LogGroup"].as_str().map_or(format!("/aws/lambda/{name}"), String::from)});
            if out["LogFormat"] == "JSON" {
                out["ApplicationLogLevel"] = json!(l["ApplicationLogLevel"].as_str().unwrap_or("INFO"));
                out["SystemLogLevel"] = json!(l["SystemLogLevel"].as_str().unwrap_or("INFO"));
            }
            version["config"]["LoggingConfig"] = out;
        }
        Ok(())
    }

    fn create(self: &Arc<Self>, input: &Value, scope: &Scope) -> Result<Value> {
        let (name, _, _) = parse_name(need(input, "FunctionName")?);
        if name.is_empty() || name.len() > 64 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)) {
            return Err(AwsError::new(400, "ValidationException", "1 validation error detected: Value at 'functionName' failed to satisfy constraint: names can use letters, numbers, - and _, up to 64 characters"));
        }
        let arn = Self::arn(scope, &name);
        if self.kv.get(FUNCTION, &arn)?.is_some() {
            return Err(conflict(format!("Function already exist: {name}")));
        }
        let role = need(input, "Role")?;
        if !role.starts_with("arn:aws") || !role.contains(":role/") {
            return Err(AwsError::new(400, "ValidationException", format!("1 validation error detected: Value '{role}' at 'role' failed to satisfy constraint: Member must be the ARN of a role")));
        }
        let image = input["PackageType"] == "Image";
        if !image && (input["Runtime"].is_null() || input["Handler"].is_null()) {
            return Err(bad("Runtime and Handler are mandatory parameters for functions created with deployment packages."));
        }
        if image != input["Code"]["ImageUri"].is_string() {
            return Err(bad("ImageUri is needed when PackageType is Image, and only then"));
        }
        let (code, sha, size) = self.code(&input["Code"])?;
        let asked = input["Architectures"][0].clone();
        let mut v = json!({"code": code, "asked_arch": asked, "layers": [], "rev": uuid::Uuid::new_v4().to_string(), "config": {
            "FunctionName": name, "FunctionArn": arn, "Role": role, "CodeSize": size, "Description": "", "Timeout": 3, "MemorySize": 128, "LastModified": stamp(), "CodeSha256": sha, "Version": "$LATEST",
            "TracingConfig": {"Mode": "PassThrough"}, "State": "Pending", "StateReason": "The function is being created.", "StateReasonCode": "Creating", "LastUpdateStatus": "Successful",
            "PackageType": if image { "Image" } else { "Zip" }, "Architectures": [asked.as_str().unwrap_or("x86_64")], "EphemeralStorage": {"Size": 512}, "SnapStart": {"ApplyOn": "None", "OptimizationStatus": "Off"}
        }});
        self.configure(&mut v, input, &arn, scope)?;
        v["config"]["RevisionId"] = v["rev"].clone();
        let mut f = json!({"name": name, "arn": arn, "region": scope.region, "account": scope.account(), "latest": v, "versions": {}, "next": 1, "aliases": {}, "urls": {}, "invoke": {}, "policies": {}, "concurrency": null, "tags": input["Tags"].as_object().cloned().unwrap_or_default(), "at": now_ms()});
        let mut shown = f["latest"]["config"].clone();
        if input["Publish"] == true {
            shown = Self::publish(&mut f, "")?;
        }
        self.save(&f)?;
        self.prepare(arn);
        Ok(shown)
    }

    /// Freezes the latest code as a new version.
    fn publish(f: &mut Value, description: &str) -> Result<Value> {
        let n = f["next"].as_u64().unwrap_or(1);
        // Without changes since the last version, that version is the answer.
        let last = f["versions"][(n - 1).to_string()].clone();
        if last["from"] == f["latest"]["rev"] && !last.is_null() {
            return Ok(last["config"].clone());
        }
        let mut v = f["latest"].clone();
        v["from"] = v["rev"].clone();
        v["rev"] = json!(uuid::Uuid::new_v4().to_string());
        let c = &mut v["config"];
        c["Version"] = json!(n.to_string());
        c["FunctionArn"] = json!(format!("{}:{n}", f["arn"].as_str().unwrap_or("")));
        (c["State"], c["LastUpdateStatus"]) = (json!("Active"), json!("Successful"));
        if !description.is_empty() {
            c["Description"] = json!(description);
        }
        for k in ["StateReason", "StateReasonCode"] {
            c.as_object_mut().unwrap().shift_remove(k);
        }
        let shown = c.clone();
        f["versions"][n.to_string()] = v;
        f["next"] = json!(n + 1);
        Ok(shown)
    }

    /// Finds a layer version by its ARN.
    fn layer(&self, arn: &str, _scope: &Scope) -> Result<Value> {
        let (base, n) = arn.rsplit_once(':').unwrap_or(("", ""));
        self.kv.get(LAYER, base)?.map(|l| l["versions"][n].clone()).filter(|v| !v.is_null()).ok_or_else(|| {
            bad(format!("Layer version {arn} does not exist here. Layers from AWS and others have to be downloaded and published to this emulator first"))
        })
    }

    // ---- requests ----

    pub async fn handle(self: &Arc<Self>, req: Request<Body>, query: Vec<(String, String)>, scope: &Scope) -> Response<Body> {
        self.route(req, query, scope).await.unwrap_or_else(|e| e.json_response())
    }

    async fn route(self: &Arc<Self>, req: Request<Body>, query: Vec<(String, String)>, scope: &Scope) -> Result<Response<Body>> {
        let (method, headers) = (req.method().clone(), req.headers().clone());
        let path: Vec<String> = req.uri().path().trim_matches('/').split('/').map(|p| url_decode(p).unwrap_or_default()).collect();
        let raw = to_bytes(req.into_body(), 80 << 20).await.map_err(|_| AwsError::new(413, "RequestTooLargeException", "Request must be smaller than 70167211 bytes"))?;
        let tags = query.iter().filter(|(k, _)| k == "tagKeys").map(|(_, v)| v.as_str()).collect::<Vec<_>>().join("\n");
        let q = |k: &str| if k == "*tagKeys" { Some(tags.as_str()) } else { query.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str()) };
        let p: Vec<&str> = path.iter().map(String::as_str).collect();

        // Calls come first, since their bodies are the caller's own.
        if let [_, "functions", name, how @ ("invocations" | "response-streaming-invocations" | "invoke-async")] = p[..] {
            return self.call(name, q("Qualifier"), how, &headers, raw, scope).await;
        }
        let input: Value = if raw.is_empty() { json!({}) } else {
            serde_json::from_slice(&raw).map_err(|e| AwsError::new(400, "InvalidRequestContentException", format!("Could not parse request body into json: {e}")))?
        };
        // Unpacking and checking code can take a while.
        tokio::task::block_in_place(|| self.change(&method, &p, &q, &input, scope))
    }

    async fn call(self: &Arc<Self>, name: &str, qualifier: Option<&str>, how: &str, headers: &HeaderMap, payload: Bytes, scope: &Scope) -> Result<Response<Body>> {
        let header = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).map(String::from);
        let (f, q) = self.find(name, scope)?;
        let q = qualifier.map(String::from).or(q);
        let v = Self::version(&f, q.as_deref())?;
        let arn = format!("{}{}", f["arn"].as_str().unwrap_or(""), q.as_ref().map_or(String::new(), |q| format!(":{q}")));
        let payload = if payload.is_empty() { Bytes::from_static(b"{}") } else { payload };
        if let Err(e) = serde_json::from_slice::<serde::de::IgnoredAny>(&payload) {
            return Err(AwsError::new(400, "InvalidRequestContentException", format!("Could not parse request body into json: Could not parse payload into json: {e}")));
        }
        let kind = if how == "invoke-async" { "Event".to_string() } else { header("x-amz-invocation-type").unwrap_or("RequestResponse".into()) };
        let limit = if kind == "Event" { 1 << 20 } else { 6 << 20 };
        if payload.len() > limit {
            return Err(AwsError::new(413, "RequestTooLargeException", format!("Request must be smaller than {limit} bytes for the InvokeFunction operation")));
        }
        let shown = v["config"]["Version"].as_str().unwrap_or("$LATEST").to_string();
        match kind.as_str() {
            "DryRun" => return reply(204, Value::Null),
            "Event" => {
                let id = self.later(&arn, payload)?;
                return Ok(Response::builder().status(202).header("x-amzn-requestid", id).header("content-type", "application/json").body(Body::empty()).unwrap());
            }
            _ => {}
        }
        let stream = how == "response-streaming-invocations";
        let o = Options { trace: header("x-amzn-trace-id").filter(|t| t.contains("Root=")), context: header("x-amz-client-context").and_then(|c| B64.decode(c).ok()).and_then(|c| String::from_utf8(c).ok()), tail: header("x-amz-log-type").as_deref() == Some("Tail") && !stream, stream, request_id: None };
        let done = self.invoke(&arn, payload, o).await?;
        let mut r = Response::builder().header("x-amz-executed-version", shown).header("x-amzn-requestid", &done.request_id);
        if !done.tail.is_empty() {
            r = r.header("x-amz-log-result", B64.encode(&done.tail));
        }
        if !stream {
            if let Some(e) = done.error {
                r = r.header("x-amz-function-error", e);
            }
            return Ok(r.header("content-type", "application/json").body(done.body).unwrap());
        }
        // The pieces go out as they arrive, wrapped in AWS's framing.
        let (pieces, end) = match done.error {
            None => (done.body, json!({})),
            Some(e) => (Body::empty(), json!({"ErrorCode": e, "ErrorDetails": String::from_utf8_lossy(&done.bytes().await)})),
        };
        let pieces = pieces.into_data_stream().filter_map(|b| async { b.ok().map(|b| Ok::<_, std::io::Error>(eventstream::raw("PayloadChunk", "application/octet-stream", &b))) });
        let last = futures_util::stream::once(async move { Ok(eventstream::event("InvokeComplete", &end)) });
        Ok(r.header("content-type", "application/vnd.amazon.eventstream").body(Body::from_stream(pieces.chain(last))).unwrap())
    }

    /// Everything except running functions: creating, reading, changing and deleting.
    fn change<'a>(self: &Arc<Self>, method: &Method, p: &[&str], q: &dyn Fn(&str) -> Option<&'a str>, input: &Value, scope: &Scope) -> Result<Response<Body>> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let (get, post, put, delete) = (method == Method::GET, method == Method::POST, method == Method::PUT, method == Method::DELETE);
        let unknown = || Err(AwsError::not_implemented(format!("lambda: {method} /{}", p.join("/"))));
        match p[1..] {
            ["functions"] if post => reply(201, self.create(input, scope)?),
            ["functions"] if get => {
                let prefix = Self::arn(scope, "");
                let mut all = vec![];
                for f in self.kv.list(FUNCTION)?.iter().filter(|f| f["arn"].as_str().is_some_and(|a| a.starts_with(&prefix))) {
                    all.push(f["latest"]["config"].clone());
                    if q("FunctionVersion") == Some("ALL") {
                        all.extend(f["versions"].as_object().into_iter().flatten().map(|(_, v)| v["config"].clone()));
                    }
                }
                page("Functions", all, q)
            }
            ["functions", name, ref rest @ ..] => {
                let (mut f, own) = self.find(name, scope)?;
                let qualifier = q("Qualifier").map(String::from).or(own);
                let arn = f["arn"].as_str().unwrap_or("").to_string();
                let same = |v: &Value| match input["RevisionId"].as_str().or(q("RevisionId")) {
                    Some(r) if *v != r => Err(AwsError::new(412, "PreconditionFailedException", "The Revision Id provided does not match the latest Revision Id. Call the GetFunction/GetAlias API to retrieve the latest Revision Id")),
                    _ => Ok(()),
                };
                match rest[..] {
                    [] if get => {
                        let v = Self::version(&f, qualifier.as_deref())?;
                        let code = match v["code"]["image"].as_str() {
                            Some(i) => json!({"RepositoryType": "ECR", "ImageUri": i, "ResolvedImageUri": i}),
                            None => json!({"RepositoryType": "S3", "Location": format!("{}/_lambda-code/{}.zip", self.base, v["code"]["zip"].as_str().unwrap_or(""))}),
                        };
                        let mut out = json!({"Configuration": v["config"], "Code": code});
                        if f["tags"].as_object().is_some_and(|t| !t.is_empty()) {
                            out["Tags"] = f["tags"].clone();
                        }
                        if !f["concurrency"].is_null() {
                            out["Concurrency"] = json!({"ReservedConcurrentExecutions": f["concurrency"]});
                        }
                        reply(200, out)
                    }
                    [] if delete => {
                        if let Some(v) = qualifier {
                            if f["aliases"].as_object().unwrap().values().any(|a| a["FunctionVersion"] == v.as_str()) {
                                return Err(conflict(format!("Alias refers to version {v}, so it cannot be deleted")));
                            }
                            if v == "$LATEST" {
                                return Err(bad("$LATEST version cannot be deleted without deleting the function."));
                            }
                            if let Some(old) = f["versions"].as_object_mut().unwrap().shift_remove(&v) {
                                self.retire(&format!("{arn}:{v}"), old["rev"].as_str().unwrap_or(""));
                            }
                            self.save(&f)?;
                            return reply(204, Value::Null);
                        }
                        self.retire(&arn, f["latest"]["rev"].as_str().unwrap_or(""));
                        for (n, v) in f["versions"].as_object().into_iter().flatten() {
                            self.retire(&format!("{arn}:{n}"), v["rev"].as_str().unwrap_or(""));
                        }
                        self.kv.delete(FUNCTION, &arn)?;
                        reply(204, Value::Null)
                    }
                    ["configuration"] if get => reply(200, Self::version(&f, qualifier.as_deref())?["config"].clone()),
                    ["configuration"] | ["code"] if put => {
                        same(&f["latest"]["rev"])?;
                        if f["latest"]["config"]["State"] == "Pending" {
                            return Err(conflict(format!("The operation cannot be performed at this time. The function is currently in the following state: Pending: {arn}")));
                        }
                        let old = f["latest"]["rev"].as_str().unwrap_or("").to_string();
                        let mut v = f["latest"].clone();
                        if rest[0] == "code" {
                            let image = v["config"]["PackageType"] == "Image";
                            if image != input["ImageUri"].is_string() {
                                return Err(bad(format!("Please provide {} when updating a function with packageType {}.", if image { "ImageUri" } else { "a zip file" }, if image { "Image" } else { "Zip" })));
                            }
                            let (code, sha, size) = self.code(input)?;
                            (v["code"], v["config"]["CodeSha256"], v["config"]["CodeSize"]) = (code, json!(sha), json!(size));
                            if let Some(a) = input["Architectures"][0].as_str() {
                                (v["asked_arch"], v["config"]["Architectures"]) = (json!(a), json!([a]));
                            }
                        } else {
                            self.configure(&mut v, input, &arn, scope)?;
                        }
                        v["rev"] = json!(uuid::Uuid::new_v4().to_string());
                        let rev = v["rev"].clone();
                        let c = &mut v["config"];
                        (c["RevisionId"], c["LastModified"], c["LastUpdateStatus"]) = (rev, json!(stamp()), json!("Successful"));
                        if input["DryRun"] == true {
                            return reply(200, v["config"].clone());
                        }
                        f["latest"] = v;
                        let mut shown = f["latest"]["config"].clone();
                        if input["Publish"] == true {
                            shown = Self::publish(&mut f, "")?;
                        }
                        // A new image or runtime may have to be downloaded first.
                        f["latest"]["config"]["LastUpdateStatus"] = json!("InProgress");
                        shown["LastUpdateStatus"] = json!("InProgress");
                        self.save(&f)?;
                        self.retire(&arn, &old);
                        self.prepare(arn);
                        reply(200, shown)
                    }
                    ["versions"] if post => {
                        if input["CodeSha256"].as_str().is_some_and(|s| f["latest"]["config"]["CodeSha256"] != s) {
                            return Err(bad("CodeSHA256 is different from current CodeSHA256 in $LATEST. Please try again with the CodeSHA256 in $LATEST."));
                        }
                        same(&f["latest"]["rev"])?;
                        let shown = Self::publish(&mut f, input["Description"].as_str().unwrap_or(""))?;
                        self.save(&f)?;
                        reply(201, shown)
                    }
                    ["versions"] if get => {
                        let mut all = vec![f["latest"]["config"].clone()];
                        all.extend(f["versions"].as_object().into_iter().flatten().map(|(_, v)| v["config"].clone()));
                        page("Versions", all, q)
                    }
                    ["aliases"] if get => {
                        let all = f["aliases"].as_object().into_iter().flatten().map(|(_, a)| a.clone()).filter(|a| q("FunctionVersion").is_none_or(|v| a["FunctionVersion"] == v)).collect();
                        page("Aliases", all, q)
                    }
                    ["aliases"] | ["aliases", _] => {
                        let name = rest.get(1).copied().or(input["Name"].as_str()).unwrap_or("").to_string();
                        let old = f["aliases"][&name].clone();
                        let full = format!("{arn}:{name}");
                        if post == !old.is_null() && !delete {
                            return Err(if post { conflict(format!("Alias already exists: {full}")) } else { missing(&format!("Cannot find alias arn: {full}")) });
                        }
                        if get {
                            return reply(200, old);
                        }
                        if delete {
                            f["aliases"].as_object_mut().unwrap().shift_remove(&name);
                            self.save(&f)?;
                            return reply(204, Value::Null);
                        }
                        same(&old["RevisionId"])?;
                        if name.is_empty() || name.bytes().all(|b| b.is_ascii_digit()) || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)) {
                            return Err(bad("An alias name needs letters, and can also use numbers, - and _"));
                        }
                        let mut a = if post { json!({"AliasArn": full, "Name": name, "Description": ""}) } else { old };
                        for k in ["FunctionVersion", "Description", "RoutingConfig"] {
                            if !input[k].is_null() {
                                a[k] = input[k].clone();
                            }
                        }
                        let weights = a["RoutingConfig"]["AdditionalVersionWeights"].as_object().cloned().unwrap_or_default();
                        for v in weights.keys().map(String::as_str).chain([need(&a, "FunctionVersion")?]) {
                            if v != "$LATEST" && f["versions"][v].is_null() {
                                return Err(missing(&format!("Function not found: {arn}:{v}")));
                            }
                        }
                        if weights.len() > 1 || weights.values().any(|w| !w.as_f64().is_some_and(|w| (0.0..=1.0).contains(&w))) {
                            return Err(bad("RoutingConfig takes one more version, with a weight between 0 and 1"));
                        }
                        if weights.is_empty() {
                            a.as_object_mut().unwrap().shift_remove("RoutingConfig");
                        }
                        a["RevisionId"] = json!(uuid::Uuid::new_v4().to_string());
                        f["aliases"][&name] = a.clone();
                        self.save(&f)?;
                        reply(if post { 201 } else { 200 }, a)
                    }
                    ["policy"] if get => {
                        let s = &f["policies"][qualifier.as_deref().unwrap_or("$LATEST")];
                        if s["Statement"].as_array().is_none_or(Vec::is_empty) {
                            return Err(missing("The resource you requested does not exist."));
                        }
                        reply(200, json!({"Policy": s.to_string(), "RevisionId": f["latest"]["rev"]}))
                    }
                    ["policy"] if post => {
                        let key = qualifier.clone().unwrap_or("$LATEST".into());
                        let (sid, action, who) = (need(input, "StatementId")?, need(input, "Action")?, need(input, "Principal")?);
                        let at = &mut f["policies"][&key];
                        if at.is_null() {
                            *at = json!({"Version": "2012-10-17", "Id": "default", "Statement": []});
                        }
                        let all = at["Statement"].as_array_mut().unwrap();
                        if all.iter().any(|s| s["Sid"] == sid) {
                            return Err(conflict(format!("The statement id ({sid}) provided already exists. Please provide a new statement id, or remove the existing statement.")));
                        }
                        let principal = if who.contains(".amazonaws.com") { json!({"Service": who}) } else if who == "*" { json!("*") } else { json!({"AWS": if who.len() == 12 { format!("arn:aws:iam::{who}:root") } else { who.into() }}) };
                        let mut s = json!({"Sid": sid, "Effect": "Allow", "Principal": principal, "Action": action, "Resource": format!("{arn}{}", qualifier.map_or(String::new(), |q| format!(":{q}")))});
                        if let Some(a) = input["SourceArn"].as_str() {
                            s["Condition"]["ArnLike"]["AWS:SourceArn"] = json!(a);
                        }
                        if let Some(a) = input["SourceAccount"].as_str() {
                            s["Condition"]["StringEquals"]["AWS:SourceAccount"] = json!(a);
                        }
                        if let Some(a) = input["FunctionUrlAuthType"].as_str() {
                            s["Condition"]["StringEquals"]["lambda:FunctionUrlAuthType"] = json!(a);
                        }
                        all.push(s.clone());
                        self.save(&f)?;
                        reply(201, json!({"Statement": s.to_string()}))
                    }
                    ["policy", sid] if delete => {
                        let all = f["policies"][qualifier.as_deref().unwrap_or("$LATEST")]["Statement"].as_array_mut().ok_or_else(|| missing("The resource you requested does not exist."))?;
                        let before = all.len();
                        all.retain(|s| s["Sid"] != sid);
                        if all.len() == before {
                            return Err(missing(&format!("Statement {sid} is not found in resource policy.")));
                        }
                        self.save(&f)?;
                        reply(204, Value::Null)
                    }
                    ["concurrency"] if get => reply(200, if f["concurrency"].is_null() { json!({}) } else { json!({"ReservedConcurrentExecutions": f["concurrency"]}) }),
                    ["concurrency"] if put || delete => {
                        f["concurrency"] = if put { json!(input["ReservedConcurrentExecutions"].as_u64().ok_or_else(|| bad("ReservedConcurrentExecutions must be given"))?) } else { Value::Null };
                        self.save(&f)?;
                        if put { reply(200, json!({"ReservedConcurrentExecutions": f["concurrency"]})) } else { reply(204, Value::Null) }
                    }
                    ["event-invoke-config", "list"] if get => {
                        let all = f["invoke"].as_object().into_iter().flatten().map(|(_, v)| v.clone()).collect();
                        page("FunctionEventInvokeConfigs", all, q)
                    }
                    ["event-invoke-config"] => {
                        let key = qualifier.unwrap_or("$LATEST".into());
                        Self::version(&f, Some(&key))?;
                        let full = format!("{arn}:{key}");
                        let old = f["invoke"][&key].clone();
                        if (get || delete) && old.is_null() {
                            return Err(missing(&format!("The function {full} doesn't have an EventInvokeConfig")));
                        }
                        if get {
                            return reply(200, old);
                        }
                        if delete {
                            f["invoke"].as_object_mut().unwrap().shift_remove(&key);
                            self.save(&f)?;
                            return reply(204, Value::Null);
                        }
                        // PUT replaces everything, and POST changes only what is given.
                        let mut c = if put || old.is_null() { json!({"FunctionArn": full, "DestinationConfig": {"OnSuccess": {}, "OnFailure": {}}}) } else { old };
                        for (k, from, to) in [("MaximumRetryAttempts", 0, 2), ("MaximumEventAgeInSeconds", 60, 21600)] {
                            if let Some(n) = input[k].as_u64() {
                                if !(from..=to).contains(&n) {
                                    return Err(bad(format!("{k} must be between {from} and {to}")));
                                }
                                c[k] = json!(n);
                            }
                        }
                        for (k, to) in input["DestinationConfig"].as_object().into_iter().flatten() {
                            if let Some(a) = to["Destination"].as_str().filter(|a| !Targets::supported(a)) {
                                return Err(AwsError::not_implemented(format!("The Lambda destination {a}")));
                            }
                            c["DestinationConfig"][k] = to.clone();
                        }
                        c["LastModified"] = json!(now_ms() as f64 / 1000.0);
                        f["invoke"][&key] = c.clone();
                        self.save(&f)?;
                        reply(200, c)
                    }
                    ["urls"] if get => page("FunctionUrlConfigs", f["urls"].as_object().into_iter().flatten().map(|(_, u)| u.clone()).collect(), q),
                    ["url"] => {
                        let key = qualifier.clone().unwrap_or("$LATEST".into());
                        let old = f["urls"][&key].clone();
                        if post && !old.is_null() {
                            return Err(conflict(format!("FunctionUrlConfig exists for this Lambda function: {arn}")));
                        }
                        if !post && old.is_null() {
                            return Err(missing("The resource you requested does not exist."));
                        }
                        if get {
                            return reply(200, old);
                        }
                        if delete {
                            f["urls"].as_object_mut().unwrap().shift_remove(&key);
                            self.save(&f)?;
                            return reply(204, Value::Null);
                        }
                        let mut u = if post {
                            Self::version(&f, Some(&key))?;
                            let letters: Vec<char> = "abcdefghijklmnopqrstuvwxyz234567".chars().collect();
                            let port = self.base.rsplit(':').next().filter(|p| p.bytes().all(|b| b.is_ascii_digit())).unwrap_or("4566");
                            json!({"FunctionUrl": format!("http://{}.lambda-url.{}.localhost:{port}/", pick(&letters, 32)?, scope.region), "FunctionArn": format!("{arn}{}", qualifier.map_or(String::new(), |q| format!(":{q}"))), "CreationTime": iso(now_ms()), "InvokeMode": "BUFFERED"})
                        } else { old };
                        for k in ["AuthType", "Cors", "InvokeMode"] {
                            if !input[k].is_null() {
                                u[k] = input[k].clone();
                            }
                        }
                        need(&u, "AuthType")?;
                        u["LastModifiedTime"] = json!(iso(now_ms()));
                        f["urls"][&key] = u.clone();
                        self.save(&f)?;
                        reply(if post { 201 } else { 200 }, u)
                    }
                    // Tools such as Terraform read these even when they are not used.
                    ["code-signing-config"] if get => reply(200, json!({"CodeSigningConfigArn": "", "FunctionName": f["name"]})),
                    ["runtime-management-config"] if get => reply(200, json!({"UpdateRuntimeOn": "Auto", "FunctionArn": arn})),
                    ["recursion-config"] if get => reply(200, json!({"RecursiveLoop": "Terminate"})),
                    ["provisioned-concurrency"] if get && q("List").is_some() => reply(200, json!({"ProvisionedConcurrencyConfigs": []})),
                    ["provisioned-concurrency"] if get => Err(AwsError::new(404, "ProvisionedConcurrencyConfigNotFoundException", "No Provisioned Concurrency Config found for this function")),
                    _ => unknown(),
                }
            }
            ["layers"] if get && q("find") == Some("LayerVersion") => {
                let a = q("Arn").unwrap_or("");
                reply(200, self.show_layer(&self.layer(a, scope).map_err(|_| missing("The resource you requested does not exist."))?, true))
            }
            ["layers"] if get => {
                let prefix = format!("arn:aws:lambda:{}:{}:layer:", scope.region, scope.account());
                let all = self.kv.list(LAYER)?.iter().filter(|l| l["arn"].as_str().is_some_and(|a| a.starts_with(&prefix))).filter_map(|l| {
                    let last = l["versions"].as_object()?.values().next_back()?;
                    Some(json!({"LayerName": l["name"], "LayerArn": l["arn"], "LatestMatchingVersion": self.show_layer(last, false)}))
                }).collect();
                page("Layers", all, q)
            }
            ["layers", name, "versions", ref rest @ ..] => {
                let name = name.rsplit(':').next().unwrap_or("");
                let arn = format!("arn:aws:lambda:{}:{}:layer:{name}", scope.region, scope.account());
                let l = self.kv.get(LAYER, &arn)?;
                match rest[..] {
                    [] if post => {
                        let mut l = l.unwrap_or(json!({"arn": arn, "name": name, "next": 1, "versions": {}}));
                        let c = &input["Content"];
                        if c["ImageUri"].is_string() {
                            return Err(bad("A layer's content has to be a zip file"));
                        }
                        let (code, sha, size) = self.code(c)?;
                        let n = l["next"].as_u64().unwrap_or(1);
                        let v = json!({"arn": format!("{arn}:{n}"), "layer": arn, "n": n, "zip": code["zip"], "sha": sha, "size": size, "created": stamp(), "description": input["Description"].as_str().unwrap_or(""), "runtimes": input["CompatibleRuntimes"], "archs": input["CompatibleArchitectures"], "license": input["LicenseInfo"]});
                        l["versions"][n.to_string()] = v.clone();
                        l["next"] = json!(n + 1);
                        self.kv.put(LAYER, &arn, &l)?;
                        reply(201, self.show_layer(&v, true))
                    }
                    [] if get => page("LayerVersions", l.iter().flat_map(|l| l["versions"].as_object().unwrap().values().rev()).map(|v| self.show_layer(v, false)).collect(), q),
                    [n] if get => reply(200, self.show_layer(l.as_ref().map(|l| &l["versions"][n]).filter(|v| !v.is_null()).ok_or_else(|| missing("The resource you requested does not exist."))?, true)),
                    [n] if delete => {
                        if let Some(mut l) = l {
                            // Functions that already use it keep their copy, as on AWS.
                            l["versions"].as_object_mut().unwrap().shift_remove(n);
                            self.kv.put(LAYER, &arn, &l)?;
                        }
                        reply(204, Value::Null)
                    }
                    _ => unknown(),
                }
            }
            ["event-source-mappings"] | ["event-source-mappings", _] => self.mapping(method, p.get(2).copied(), q, input, scope),
            ["account-settings"] if get => {
                let all = self.kv.list(FUNCTION)?;
                let size: i64 = all.iter().filter_map(|f| f["latest"]["config"]["CodeSize"].as_i64()).sum();
                reply(200, json!({"AccountLimit": {"TotalCodeSize": 80530636800i64, "CodeSizeUnzipped": 262144000, "CodeSizeZipped": 52428800, "ConcurrentExecutions": 1000, "UnreservedConcurrentExecutions": 1000}, "AccountUsage": {"TotalCodeSize": size, "FunctionCount": all.len()}}))
            }
            ["tags", arn] => {
                let kind = if arn.contains(":event-source-mapping:") { SOURCE } else { FUNCTION };
                let id = if kind == SOURCE { arn.rsplit(':').next().unwrap_or("") } else { arn };
                let mut f = self.kv.get(kind, id)?.ok_or_else(|| missing(&format!("Function not found: {arn}")))?;
                if get {
                    return reply(200, json!({"Tags": f["tags"]}));
                }
                let tags = f["tags"].as_object_mut().unwrap();
                if post {
                    tags.extend(input["Tags"].as_object().cloned().unwrap_or_default());
                } else {
                    // The key arrives once for each tag, so all are read here.
                    let gone: Vec<&str> = q("*tagKeys").into_iter().flat_map(|k| k.split('\n')).collect();
                    tags.retain(|k, _| !gone.contains(&k.as_str()));
                }
                self.kv.put(kind, id, &f)?;
                reply(204, Value::Null)
            }
            _ => unknown(),
        }
    }

    fn show_layer(&self, v: &Value, content: bool) -> Value {
        let mut out = json!({"LayerVersionArn": v["arn"], "Version": v["n"], "Description": v["description"], "CreatedDate": v["created"]});
        for (to, from) in [("CompatibleRuntimes", "runtimes"), ("CompatibleArchitectures", "archs"), ("LicenseInfo", "license")] {
            if !v[from].is_null() {
                out[to] = v[from].clone();
            }
        }
        if content {
            out["LayerArn"] = v["layer"].clone();
            out["Content"] = json!({"Location": format!("{}/_lambda-code/{}.zip", self.base, v["zip"].as_str().unwrap_or("")), "CodeSha256": v["sha"], "CodeSize": v["size"]});
        }
        out
    }

    /// The download link GetFunction gives out.
    pub fn download(&self, name: &str) -> Response<Body> {
        let known = name.strip_suffix(".zip").is_some_and(|n| n.len() == 64 && n.bytes().all(|b| b.is_ascii_hexdigit()));
        match known.then(|| std::fs::read(self.folder.join(name)).ok()).flatten() {
            Some(b) => Response::builder().header("content-type", "application/zip").body(Body::from(b)).unwrap(),
            None => httpevent::problem(404, "Not Found"),
        }
    }

    /// Answers a request to a function's own address.
    pub async fn serve_url(self: &Arc<Self>, id: &str, path: &str, domain: &str, req: Request<Body>) -> Response<Body> {
        let found = self.kv.list(FUNCTION).unwrap_or_default().into_iter().find_map(|f| {
            let u = f["urls"].as_object()?.values().find(|u| u["FunctionUrl"].as_str().is_some_and(|x| x.starts_with(&format!("http://{id}."))))?.clone();
            Some(u)
        });
        let Some(u) = found else { return httpevent::problem(404, "Not Found") };
        let (head, body) = req.into_parts();
        if let Some(r) = httpevent::preflight(&u["Cors"], &head.method, &head.headers) {
            return r;
        }
        let signed = head.headers.contains_key("authorization") || head.uri.query().is_some_and(|q| q.contains("X-Amz-Signature="));
        if u["AuthType"] == "AWS_IAM" && !signed {
            return httpevent::problem(403, "Forbidden");
        }
        let Ok(body) = to_bytes(body, 6 << 20).await else { return httpevent::problem(413, "Request Too Long") };
        let request_id = uuid::Uuid::new_v4().to_string();
        let trace = head.headers.get("x-amzn-trace-id").and_then(|v| v.to_str().ok()).filter(|t| t.contains("Root=")).map(String::from);
        let event = httpevent::version_two(&httpevent::Request { method: head.method.as_str(), path, query: head.uri.query().unwrap_or(""), headers: &head.headers, body: &body, route: "$default", stage: "$default", api: id, domain, request_id: &request_id });
        let stream = u["InvokeMode"] == "RESPONSE_STREAM";
        let failed = || httpevent::problem(502, "Internal Server Error");
        let done = match self.invoke(u["FunctionArn"].as_str().unwrap_or(""), event.to_string().into(), Options { stream, trace, request_id: Some(request_id), ..Default::default() }).await {
            Ok(d) if d.error.is_none() => d,
            Err(e) if e.status == 429 => return httpevent::problem(429, "Too Many Requests"),
            _ => return failed(),
        };
        let mut r = if stream { httpevent::streamed(done.kind.clone(), done.body).await.unwrap_or_else(failed) } else { httpevent::response(&done.bytes().await, true).unwrap_or_else(failed) };
        httpevent::add_cors(&u["Cors"], &head.headers, r.headers_mut());
        r
    }

    /// What the web interface shows next to each function.
    pub fn status(&self) -> Value {
        json!(self.kv.list(FUNCTION).unwrap_or_default().iter().map(|f| (f["arn"].as_str().unwrap_or("").to_string(), self.containers_of(f["arn"].as_str().unwrap_or("")))).collect::<serde_json::Map<_, _>>())
    }
}

fn page<'a>(name: &str, all: Vec<Value>, q: &dyn Fn(&str) -> Option<&'a str>) -> Result<Response<Body>> {
    let from: usize = q("Marker").map_or(Ok(0), |m| m.parse().map_err(|_| bad("Invalid marker")))?;
    let limit = q("MaxItems").and_then(|m| m.parse().ok()).unwrap_or(50).clamp(1, 50);
    let mut out = json!({});
    if all.len() > from + limit {
        out["NextMarker"] = json!((from + limit).to_string());
    }
    out[name] = all.into_iter().skip(from).take(limit).collect();
    reply(200, out)
}
