//! ECS. Tasks run as groups of Docker containers that share localhost and volumes, as on Fargate.
use crate::{Scope, awsjson, containers::Containers, elb::Elb, error::{AwsError, Result}, kv::Kv, logs::Logs, s3::store::Store, secrets::Secrets, ssm::Ssm, targets::Targets, util::now_ms};
use axum::{body::Body, http::{Request, Response}};
use serde_json::{Map, Value, json};
use std::{collections::HashMap, sync::{Arc, Mutex, MutexGuard}};
use tokio::sync::Notify;

mod run;
mod service;

const CLUSTER: &str = "ecs-cluster";
const DEFINITION: &str = "ecs-definition";
const SERVICE: &str = "ecs-service";
const TASK: &str = "ecs-task";
const SETTING: &str = "ecs-setting";

pub struct Ecs {
    kv: Arc<Kv>,
    logs: Arc<Logs>,
    s3: Arc<Store>,
    secrets: Arc<Secrets>,
    ssm: Arc<Ssm>,
    elb: Arc<Elb>,
    targets: Arc<Targets>,
    pub containers: Arc<Containers>,
    lock: Mutex<()>,
    /// Tells the service scheduler that something changed.
    wake: Notify,
    /// Tells a task that it should stop.
    tasks: Mutex<HashMap<String, Arc<Notify>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
fn client(m: impl Into<String>) -> AwsError {
    AwsError::new(400, "ClientException", m)
}
fn invalid(m: impl Into<String>) -> AwsError {
    AwsError::new(400, "InvalidParameterException", m)
}
fn seconds() -> Value {
    json!(now_ms() as f64 / 1000.0)
}
fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}
fn set(v: &Value) -> bool {
    match v { Value::Null | Value::Bool(false) => false, Value::Array(a) => !a.is_empty(), Value::Object(o) => !o.is_empty(), Value::String(s) => !s.is_empty(), _ => true }
}
/// Says no to settings that would otherwise be silently ignored.
fn refuse(v: &Value, names: &[&str]) -> Result<()> {
    names.iter().find(|n| set(&v[**n])).map_or(Ok(()), |n| Err(AwsError::not_implemented(format!("The ECS setting {n}"))))
}
/// Leaves out what is only for us; those names start with a capital letter.
fn public(mut v: Value, tags: bool) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.retain(|k, v| !k.starts_with(char::is_uppercase) && !v.is_null());
        if !tags {
            o.shift_remove("tags");
        }
    }
    v
}
fn last(arn: &str) -> &str {
    arn.rsplit('/').next().unwrap_or(arn)
}

/// Processor and memory sizes that Fargate offers, in units and MiB.
fn fargate_size(cpu: i64, memory: i64) -> bool {
    let gb = memory / 1024;
    let whole = memory % 1024 == 0;
    match cpu {
        256 => matches!(memory, 512 | 1024 | 2048),
        512 => whole && (1..=4).contains(&gb),
        1024 => whole && (2..=8).contains(&gb),
        2048 => whole && (4..=16).contains(&gb),
        4096 => whole && (8..=30).contains(&gb),
        8192 => whole && (16..=60).contains(&gb) && gb % 4 == 0,
        16384 => whole && (32..=120).contains(&gb) && gb % 8 == 0,
        _ => false,
    }
}
/// Sizes may be written as `512` or `.5 vCPU` and `1024` or `1 GB`.
fn size(v: &Value, unit: &str) -> Option<i64> {
    let s = v.as_str()?.trim().to_lowercase();
    match s.strip_suffix(unit) { Some(n) => n.trim().parse::<f64>().ok().map(|n| (n * 1024.0) as i64), None => s.parse().ok() }
}

impl Ecs {
    #[allow(clippy::too_many_arguments)]
    pub fn new(kv: Arc<Kv>, logs: Arc<Logs>, s3: Arc<Store>, secrets: Arc<Secrets>, ssm: Arc<Ssm>, elb: Arc<Elb>, targets: Arc<Targets>, containers: Arc<Containers>) -> Result<Arc<Ecs>> {
        // Containers do not outlive the emulator, so tasks from last time have ended.
        for mut t in kv.list(TASK)? {
            if t["lastStatus"] != "STOPPED" {
                for (k, v) in [("lastStatus", json!("STOPPED")), ("desiredStatus", json!("STOPPED")), ("stopCode", json!("TerminationNotice")), ("stoppedReason", json!("The emulator was restarted")), ("stoppedAt", seconds())] {
                    t[k] = v;
                }
                for c in t["containers"].as_array_mut().into_iter().flatten() {
                    c["lastStatus"] = json!("STOPPED");
                }
                kv.put(TASK, text(&t, "taskArn"), &t)?;
            }
        }
        Ok(Arc::new(Ecs { kv, logs, s3, secrets, ssm, elb, targets, containers, lock: Mutex::default(), wake: Notify::new(), tasks: Mutex::default() }))
    }

    pub async fn handle(self: &Arc<Self>, req: Request<Body>, scope: &Scope) -> Response<Body> {
        let go = async {
            let (op, input) = awsjson::read(req, 2 << 20).await?;
            tokio::task::block_in_place(|| self.call(&op, &input, scope))
        };
        go.await.map_or_else(|e: AwsError| e.json_response(), |v| awsjson::reply(&v))
    }

    // ---- finding things ----

    fn cluster_arn(id: &Value, scope: &Scope) -> String {
        match id.as_str().filter(|c| !c.is_empty()).unwrap_or("default") {
            a if a.starts_with("arn:") => a.into(),
            n => format!("arn:aws:ecs:{}:{}:cluster/{n}", scope.region, scope.account()),
        }
    }

    fn cluster(&self, id: &Value, scope: &Scope) -> Result<Value> {
        self.kv.get(CLUSTER, &Self::cluster_arn(id, scope))?.filter(|c| c["status"] == "ACTIVE").ok_or_else(|| AwsError::new(400, "ClusterNotFoundException", "Cluster not found."))
    }

    /// A task definition by name, `name:revision` or ARN.
    fn definition(&self, id: &str, scope: &Scope) -> Result<Value> {
        let gone = || client("Unable to describe task definition.");
        let name = if id.starts_with("arn:") { last(id) } else { id };
        if let Some((family, n)) = name.split_once(':') {
            let arn = if id.starts_with("arn:") { id.to_string() } else { format!("arn:aws:ecs:{}:{}:task-definition/{family}:{n}", scope.region, scope.account()) };
            return self.kv.get(DEFINITION, &arn)?.ok_or_else(gone);
        }
        self.definitions(scope)?.into_iter().rfind(|d| d["family"] == name && d["status"] == "ACTIVE").ok_or_else(gone)
    }

    /// Every task definition in this region, by name and then number.
    fn definitions(&self, scope: &Scope) -> Result<Vec<Value>> {
        let start = format!("arn:aws:ecs:{}:{}:", scope.region, scope.account());
        let mut all = self.kv.list(DEFINITION)?;
        all.retain(|d| text(d, "taskDefinitionArn").starts_with(&start));
        all.sort_by_key(|d| (text(d, "family").to_string(), d["revision"].as_i64()));
        Ok(all)
    }

    fn in_cluster(&self, kind: &str, cluster: &Value) -> Result<Vec<Value>> {
        let mut all = self.kv.list(kind)?;
        all.retain(|x| x["clusterArn"] == cluster["clusterArn"]);
        Ok(all)
    }

    fn service(&self, cluster: &Value, id: &str) -> Result<Option<Value>> {
        let arn = format!("{}/{}", text(cluster, "clusterArn").replace(":cluster/", ":service/"), last(id));
        self.kv.get(SERVICE, &arn)
    }

    fn change(&self, kind: &str, id: &str, f: impl FnOnce(&mut Value)) -> Option<Value> {
        let _guard = lock(&self.lock);
        let mut v = self.kv.get(kind, id).ok()??;
        f(&mut v);
        let _ = self.kv.put(kind, id, &v);
        Some(v)
    }

    fn cluster_view(&self, c: &Value, include: &[&str]) -> Result<Value> {
        let tasks = self.in_cluster(TASK, c)?;
        let count = |s: &[&str]| tasks.iter().filter(|t| s.contains(&text(t, "lastStatus"))).count();
        let mut v = public(c.clone(), include.contains(&"TAGS"));
        v["runningTasksCount"] = json!(count(&["RUNNING"]));
        v["pendingTasksCount"] = json!(count(&["PROVISIONING", "PENDING", "ACTIVATING"]));
        v["activeServicesCount"] = json!(self.in_cluster(SERVICE, c)?.iter().filter(|s| s["status"] == "ACTIVE").count());
        v["registeredContainerInstancesCount"] = json!(0);
        if !include.contains(&"SETTINGS") {
            v.as_object_mut().unwrap().shift_remove("settings");
        }
        Ok(v)
    }

    // ---- task definitions ----

    fn register(&self, input: &Value, scope: &Scope) -> Result<Value> {
        let family = input["family"].as_str().filter(|f| !f.is_empty() && f.len() <= 255 && f.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')).ok_or_else(|| client("Family contains invalid characters."))?;
        refuse(input, &["proxyConfiguration", "inferenceAccelerators", "trustedExecutionConfiguration"])?;
        let fargate = list(&input["requiresCompatibilities"]).any(|c| c == "FARGATE");
        let mode = input["networkMode"].as_str().unwrap_or("bridge");
        if !["bridge", "host", "awsvpc", "none"].contains(&mode) {
            return Err(client("Invalid networkMode"));
        }
        let (cpu, memory) = (size(&input["cpu"], "vcpu"), size(&input["memory"], "gb"));
        if fargate {
            if mode != "awsvpc" {
                return Err(client("Fargate only supports network mode \u{2018}awsvpc\u{2019}."));
            }
            let c = cpu.ok_or_else(|| client("Fargate requires that 'cpu' be defined at the task level."))?;
            let m = memory.ok_or_else(|| client("Fargate requires that 'memory' be defined at the task level."))?;
            if !fargate_size(c, m) {
                return Err(client(format!("No Fargate configuration exists for given values: {c} CPU, {m} memory. See the Amazon ECS documentation for the valid values.")));
            }
        }
        if input["runtimePlatform"]["operatingSystemFamily"].as_str().is_some_and(|o| o.starts_with("WINDOWS")) {
            return Err(AwsError::not_implemented("Running Windows containers"));
        }
        let mut volumes = input["volumes"].as_array().cloned().unwrap_or_default();
        for v in &mut volumes {
            refuse(v, &["fsxWindowsFileServerVolumeConfiguration", "s3filesVolumeConfiguration", "configuredAtLaunch"])?;
            if fargate && (set(&v["host"]["sourcePath"]) || set(&v["dockerVolumeConfiguration"])) {
                return Err(client("Fargate compatible task definitions do not support host sourcePath or dockerVolumeConfiguration."));
            }
            if v["host"].is_null() && v["efsVolumeConfiguration"].is_null() && v["dockerVolumeConfiguration"].is_null() {
                v["host"] = json!({});
            }
        }
        let mut parts = input["containerDefinitions"].as_array().filter(|c| !c.is_empty()).ok_or_else(|| client("Container list cannot be empty."))?.clone();
        let names: Vec<String> = parts.iter().map(|c| text(c, "name").to_string()).collect();
        for c in &mut parts {
            let name = text(c, "name").to_string();
            if name.is_empty() {
                return Err(client("Container.name should not be null or blank."));
            }
            if text(c, "image").is_empty() {
                return Err(client("Container.image should not be null or blank."));
            }
            if names.iter().filter(|n| **n == name).count() > 1 {
                return Err(client(format!("Container names must be unique. '{name}' is used more than once.")));
            }
            refuse(c, &["repositoryCredentials", "resourceRequirements", "firelensConfiguration", "credentialSpecs"])?;
            refuse(&c["linuxParameters"], &["devices"])?;
            if fargate && c["privileged"] == true {
                return Err(client("Fargate compatible task definitions do not support 'privileged'."));
            }
            if memory.is_none() && c["memory"].is_null() && c["memoryReservation"].is_null() {
                return Err(client(format!("Invalid setting for container '{name}'. At least one of 'memory' or 'memoryReservation' must be specified.")));
            }
            for d in list(&c["dependsOn"]) {
                let to = text(d, "containerName");
                let other = input["containerDefinitions"].as_array().unwrap().iter().find(|o| o["name"] == to).filter(|_| to != name).ok_or_else(|| client(format!("Invalid container dependency: {name} depends on {to}, which is not another container in this task.")))?;
                match text(d, "condition") {
                    "START" => {}
                    "HEALTHY" if other["healthCheck"].is_null() => return Err(client(format!("Container '{to}' has no health check, so '{name}' cannot wait for it to be HEALTHY."))),
                    "HEALTHY" => {}
                    "COMPLETE" | "SUCCESS" if other["essential"] != false => return Err(client(format!("Container '{to}' is essential, so '{name}' cannot wait for it to finish."))),
                    "COMPLETE" | "SUCCESS" => {}
                    x => return Err(client(format!("Invalid dependency condition '{x}'."))),
                }
            }
            if let Some(d) = c["logConfiguration"]["logDriver"].as_str() {
                match d {
                    "json-file" => {}
                    "awslogs" => {
                        if fargate && input["executionRoleArn"].is_null() {
                            return Err(client("Fargate requires task definition to have execution role ARN to support log driver awslogs."));
                        }
                        let o = &c["logConfiguration"]["options"];
                        if o["awslogs-group"].is_null() || fargate && o["awslogs-stream-prefix"].is_null() {
                            return Err(client("Log driver awslogs requires options: awslogs-group, awslogs-stream-prefix, awslogs-region"));
                        }
                    }
                    d => return Err(AwsError::not_implemented(format!("The log driver {d}"))),
                }
            }
            if fargate && set(&c["secrets"]) && input["executionRoleArn"].is_null() {
                return Err(client("Fargate requires task definition to have execution role ARN to support container secrets."));
            }
            for m in list(&c["mountPoints"]) {
                if !volumes.iter().any(|v| v["name"] == m["sourceVolume"]) {
                    return Err(client(format!("Unknown volume '{}'.", text(m, "sourceVolume"))));
                }
            }
            for p in c["portMappings"].as_array_mut().into_iter().flatten() {
                refuse(p, &["containerPortRange"])?;
                let port = p["containerPort"].as_i64().filter(|p| (1..=65535).contains(p)).ok_or_else(|| client("containerPort must be between 1 and 65535."))?;
                if mode == "awsvpc" || mode == "host" {
                    if p["hostPort"].as_i64().is_some_and(|h| h != 0 && h != port) {
                        return Err(client(format!("When networkMode={mode}, the host ports and container ports in port mappings must match.")));
                    }
                    p["hostPort"] = json!(port);
                } else if p["hostPort"].is_null() {
                    p["hostPort"] = json!(0);
                }
                if p["protocol"].is_null() {
                    p["protocol"] = json!("tcp");
                }
            }
            for (k, v) in [("cpu", json!(0)), ("essential", json!(true)), ("portMappings", json!([])), ("environment", json!([])), ("mountPoints", json!([])), ("volumesFrom", json!([])), ("systemControls", json!([]))] {
                if c[k].is_null() {
                    c[k] = v;
                }
            }
        }
        if !parts.iter().any(|c| c["essential"] == true) {
            return Err(client("At least one container must be marked as essential."));
        }
        // A loop of dependencies would never start.
        let mut done: Vec<&str> = vec![];
        while let Some(c) = parts.iter().find(|c| !done.contains(&text(c, "name")) && list(&c["dependsOn"]).all(|d| done.contains(&text(d, "containerName")))) {
            done.push(text(c, "name"));
        }
        if done.len() < parts.len() {
            return Err(client("The container dependencies form a loop."));
        }

        let _guard = lock(&self.lock);
        let n = self.definitions(scope)?.iter().filter(|d| d["family"] == family).filter_map(|d| d["revision"].as_i64()).max().unwrap_or(0) + 1;
        let arn = format!("arn:aws:ecs:{}:{}:task-definition/{family}:{n}", scope.region, scope.account());
        let mut d = json!({"taskDefinitionArn": arn, "containerDefinitions": parts, "family": family, "taskRoleArn": input["taskRoleArn"], "executionRoleArn": input["executionRoleArn"], "networkMode": input["networkMode"], "revision": n, "volumes": volumes,
            "status": "ACTIVE", "requiresAttributes": [], "placementConstraints": input["placementConstraints"].as_array().cloned().unwrap_or_default(), "compatibilities": if mode == "awsvpc" && cpu.is_some() { json!(["EC2", "FARGATE"]) } else { json!(["EC2"]) },
            "registeredAt": seconds(), "registeredBy": format!("arn:aws:iam::{}:root", scope.account()), "tags": input["tags"].as_array().cloned().unwrap_or_default()});
        for k in ["requiresCompatibilities", "runtimePlatform", "pidMode", "ipcMode", "ephemeralStorage"] {
            d[k] = input[k].clone();
        }
        if let Some(c) = cpu { d["cpu"] = json!(c.to_string()); }
        if let Some(m) = memory { d["memory"] = json!(m.to_string()); }
        self.kv.put(DEFINITION, &arn, &d)?;
        Ok(d)
    }

    // ---- tasks ----

    /// Starts tasks. `by` is the service deployment that wants them, or whatever the caller gave.
    pub fn launch(self: &Arc<Self>, cluster: &Value, input: &Value, by: &str, scope: &Scope) -> Result<Vec<Value>> {
        let mut def = self.definition(text(input, "taskDefinition"), scope)?;
        if def["status"] == "INACTIVE" && by.is_empty() {
            return Err(client("TaskDefinition is inactive"));
        }
        let strategy = list(&input["capacityProviderStrategy"]).next().and_then(|s| s["capacityProvider"].as_str());
        let kind = match (input["launchType"].as_str(), strategy) {
            (Some(_), Some(_)) => return Err(invalid("Specifying both a launch type and capacity provider strategy is not supported. Remove one and try again.")),
            (Some(k @ ("FARGATE" | "EC2" | "EXTERNAL")), _) => k,
            (Some(k), _) => return Err(AwsError::not_implemented(format!("The launch type {k}"))),
            (_, Some("FARGATE" | "FARGATE_SPOT")) => "FARGATE",
            (_, Some(p)) => return Err(invalid(format!("The specified capacity provider '{p}' was not found. Specify a valid name or ARN and try again."))),
            _ if list(&def["requiresCompatibilities"]).any(|c| c == "FARGATE") && !list(&def["requiresCompatibilities"]).any(|c| c == "EC2") => "FARGATE",
            _ => "EC2",
        };
        if kind == "FARGATE" && !list(&def["requiresCompatibilities"]).any(|c| c == "FARGATE") {
            return Err(invalid("Task definition does not support launch_type FARGATE."));
        }
        let vpc = &input["networkConfiguration"]["awsvpcConfiguration"];
        if def["networkMode"] == "awsvpc" && list(&vpc["subnets"]).next().is_none() {
            return Err(invalid("Network Configuration must be provided when networkMode 'awsvpc' is specified."));
        }
        if def["networkMode"] != "awsvpc" && !vpc.is_null() {
            return Err(invalid("Network Configuration is not valid for the given networkMode of this task definition."));
        }
        refuse(input, &["volumeConfigurations"])?;
        // What this run changes about the definition.
        let o = &input["overrides"];
        for c in list(&o["containerOverrides"]) {
            refuse(c, &["resourceRequirements"])?;
            let name = text(c, "name");
            let to = def["containerDefinitions"].as_array_mut().unwrap().iter_mut().find(|d| d["name"] == name).ok_or_else(|| invalid(format!("Override for container named {name} is not a container in the TaskDefinition.")))?;
            for (k, v) in c.as_object().into_iter().flatten().filter(|(k, v)| *k != "name" && !v.is_null()) {
                if k == "environment" || k == "environmentFiles" {
                    let mut all = to[k].as_array().cloned().unwrap_or_default();
                    all.retain(|e| k != "environment" || !list(v).any(|n| n["name"] == e["name"]));
                    all.extend(list(v).cloned());
                    to[k] = json!(all);
                } else {
                    to[k] = v.clone();
                }
            }
        }
        for k in ["cpu", "memory", "taskRoleArn", "executionRoleArn", "ephemeralStorage"] {
            if set(&o[k]) { def[k] = o[k].clone(); }
        }
        let mut tags = input["tags"].as_array().cloned().unwrap_or_default();
        if input["propagateTags"] == "TASK_DEFINITION" {
            tags.extend(list(&def["tags"]).filter(|t| !list(&input["tags"]).any(|x| x["key"] == t["key"])).cloned().collect::<Vec<_>>());
        }
        let mut made = vec![];
        for _ in 0..input["count"].as_i64().unwrap_or(1).clamp(0, 10) {
            let id = uuid::Uuid::new_v4().simple().to_string();
            let arn = format!("{}/{id}", text(cluster, "clusterArn").replace(":cluster/", ":task/"));
            let parts: Vec<Value> = list(&def["containerDefinitions"]).map(|c| json!({"containerArn": format!("{}/{}", arn.replace(":task/", ":container/"), uuid::Uuid::new_v4()), "taskArn": arn, "name": c["name"], "image": c["image"], "lastStatus": "PENDING", "networkInterfaces": [], "networkBindings": [], "healthStatus": "UNKNOWN", "cpu": c["cpu"].to_string(), "memory": c["memory"].as_i64().map(|m| m.to_string())})).collect();
            let mut t = json!({"attachments": [], "attributes": [], "availabilityZone": format!("{}a", scope.region), "clusterArn": cluster["clusterArn"], "containers": parts, "cpu": def["cpu"], "createdAt": seconds(), "desiredStatus": "RUNNING", "enableExecuteCommand": input["enableExecuteCommand"] == true,
                "group": input["group"].as_str().map_or(format!("family:{}", text(&def, "family")), String::from), "healthStatus": "UNKNOWN", "lastStatus": "PROVISIONING", "launchType": kind, "memory": def["memory"], "overrides": {"containerOverrides": o["containerOverrides"].as_array().cloned().unwrap_or_default(), "inferenceAcceleratorOverrides": []},
                "taskArn": arn, "taskDefinitionArn": def["taskDefinitionArn"], "version": 1, "tags": tags, "startedBy": input["startedBy"], "ClientToken": input["clientToken"], "Definition": def, "Connect": input["Connect"], "Region": scope.region, "Account": scope.account()});
            if !by.is_empty() { t["startedBy"] = json!(by); }
            if let Some(s) = strategy { t["capacityProviderName"] = json!(s); }
            if kind == "FARGATE" {
                (t["platformVersion"], t["platformFamily"], t["ephemeralStorage"]) = (json!("1.4.0"), json!("Linux"), if def["ephemeralStorage"].is_null() { json!({"sizeInGiB": 20}) } else { def["ephemeralStorage"].clone() });
            }
            if def["networkMode"] == "awsvpc" {
                t["attachments"] = json!([{"id": uuid::Uuid::new_v4().to_string(), "type": "ElasticNetworkInterface", "status": "PRECREATED", "details": [{"name": "subnetId", "value": vpc["subnets"][0]}]}]);
            }
            self.kv.put(TASK, &arn, &t)?;
            let stop = Arc::new(Notify::new());
            lock(&self.tasks).insert(arn.clone(), stop.clone());
            tokio::spawn(self.clone().run(arn, stop));
            made.push(public(t, true));
        }
        Ok(made)
    }

    pub fn stop(&self, arn: &str, code: &str, reason: &str) -> Option<Value> {
        let t = self.change(TASK, arn, |t| {
            if t["desiredStatus"] != "STOPPED" {
                for (k, v) in [("desiredStatus", json!("STOPPED")), ("stopCode", json!(code)), ("stoppedReason", json!(reason)), ("stoppingAt", seconds())] {
                    t[k] = v;
                }
                t["version"] = json!(t["version"].as_i64().unwrap_or(0) + 1);
            }
        });
        if let Some(n) = lock(&self.tasks).get(arn) {
            n.notify_one();
        }
        t
    }

    /// For EventBridge rules and schedules that start tasks.
    pub fn from_event(self: &Arc<Self>, cluster: &str, p: &Value, input: &str, by: &str) -> Result<()> {
        let scope = &Scope::new("", cluster.split(':').nth(3).unwrap_or("us-east-1"), "ecs").with_account(cluster.split(':').nth(4).unwrap_or(""));
        let vpc = &p["NetworkConfiguration"]["awsvpcConfiguration"];
        let mut run = json!({"taskDefinition": p["TaskDefinitionArn"], "count": p["TaskCount"].as_i64().unwrap_or(1), "launchType": p["LaunchType"], "group": p["Group"], "startedBy": by, "propagateTags": p["PropagateTags"], "enableExecuteCommand": p["EnableExecuteCommand"],
            "overrides": serde_json::from_str::<Value>(input).ok().filter(|v| v["containerOverrides"].is_array()).unwrap_or(json!({}))});
        if !vpc.is_null() {
            run["networkConfiguration"] = json!({"awsvpcConfiguration": {"subnets": vpc["Subnets"], "securityGroups": vpc["SecurityGroups"], "assignPublicIp": vpc["AssignPublicIp"]}});
        }
        if let Some(s) = p["CapacityProviderStrategy"].as_array() {
            run["capacityProviderStrategy"] = json!(s);
        }
        self.launch(&self.cluster(&json!(cluster), scope)?, &run, "", scope).map(drop)
    }

    fn find_task(&self, cluster: &Value, id: &str) -> Result<Option<Value>> {
        self.kv.get(TASK, &format!("{}/{}", text(cluster, "clusterArn").replace(":cluster/", ":task/"), last(id)))
    }

    // ---- the API ----

    pub fn call(self: &Arc<Self>, op: &str, input: &Value, scope: &Scope) -> Result<Value> {
        let include: Vec<&str> = list(&input["include"]).filter_map(Value::as_str).collect();
        let page = |name: &str, all: Vec<Value>| -> Result<Value> {
            let from: usize = input["nextToken"].as_str().map_or(Ok(0), |t| t.parse().map_err(|_| invalid("Invalid token")))?;
            let n = input["maxResults"].as_u64().unwrap_or(100).clamp(1, 100) as usize;
            let mut out = json!({});
            if all.len() > from + n { out["nextToken"] = json!((from + n).to_string()); }
            out[name] = all.into_iter().skip(from).take(n).collect();
            Ok(out)
        };
        let missing = |arn: &str| json!({"arn": arn, "reason": "MISSING"});
        match op {
            "CreateCluster" => {
                refuse(input, &["serviceConnectDefaults"])?;
                let arn = Self::cluster_arn(&input["clusterName"], scope);
                let _guard = lock(&self.lock);
                let c = match self.kv.get(CLUSTER, &arn)?.filter(|c| c["status"] == "ACTIVE") {
                    Some(c) => c,
                    None => json!({"clusterArn": arn, "clusterName": last(&arn), "status": "ACTIVE", "statistics": [], "tags": input["tags"].as_array().cloned().unwrap_or_default(), "configuration": input["configuration"],
                        "settings": input["settings"].as_array().cloned().unwrap_or(vec![json!({"name": "containerInsights", "value": "disabled"})]), "capacityProviders": input["capacityProviders"].as_array().cloned().unwrap_or_default(), "defaultCapacityProviderStrategy": input["defaultCapacityProviderStrategy"].as_array().cloned().unwrap_or_default()}),
                };
                self.kv.put(CLUSTER, &arn, &c)?;
                Ok(json!({"cluster": self.cluster_view(&c, &["TAGS", "SETTINGS"])?}))
            }
            "UpdateCluster" | "UpdateClusterSettings" | "PutClusterCapacityProviders" => {
                refuse(input, &["serviceConnectDefaults"])?;
                let c = self.cluster(&input["cluster"], scope)?;
                let c = self.change(CLUSTER, text(&c, "clusterArn"), |c| for k in ["settings", "configuration", "capacityProviders", "defaultCapacityProviderStrategy"] {
                    if !input[k].is_null() { c[k] = input[k].clone(); }
                }).unwrap_or(c);
                Ok(json!({"cluster": self.cluster_view(&c, &["SETTINGS"])?}))
            }
            "DescribeClusters" => {
                let ids: Vec<Value> = input["clusters"].as_array().filter(|c| !c.is_empty()).cloned().unwrap_or(vec![json!("default")]);
                let (mut found, mut lost) = (vec![], vec![]);
                for id in ids {
                    match self.kv.get(CLUSTER, &Self::cluster_arn(&id, scope))? { Some(c) => found.push(self.cluster_view(&c, &include)?), None => lost.push(missing(&Self::cluster_arn(&id, scope))) }
                }
                Ok(json!({"clusters": found, "failures": lost}))
            }
            "ListClusters" => {
                let start = format!("arn:aws:ecs:{}:{}:", scope.region, scope.account());
                page("clusterArns", self.kv.list(CLUSTER)?.iter().filter(|c| c["status"] == "ACTIVE" && text(c, "clusterArn").starts_with(&start)).map(|c| c["clusterArn"].clone()).collect())
            }
            "DeleteCluster" => {
                let c = self.cluster(&input["cluster"], scope)?;
                if self.in_cluster(SERVICE, &c)?.iter().any(|s| s["status"] == "ACTIVE") {
                    return Err(AwsError::new(400, "ClusterContainsServicesException", "The Cluster cannot be deleted while Services are active."));
                }
                if self.in_cluster(TASK, &c)?.iter().any(|t| t["lastStatus"] != "STOPPED") {
                    return Err(AwsError::new(400, "ClusterContainsTasksException", "The Cluster cannot be deleted while Tasks are active."));
                }
                let c = self.change(CLUSTER, text(&c, "clusterArn"), |c| c["status"] = json!("INACTIVE")).unwrap_or(c);
                Ok(json!({"cluster": self.cluster_view(&c, &[])?}))
            }

            "RegisterTaskDefinition" => {
                let d = self.register(input, scope)?;
                Ok(json!({"tags": d["tags"], "taskDefinition": public(d, false)}))
            }
            "DescribeTaskDefinition" => {
                let d = self.definition(text(input, "taskDefinition"), scope)?;
                Ok(json!({"tags": if include.contains(&"TAGS") { d["tags"].clone() } else { json!([]) }, "taskDefinition": public(d, false)}))
            }
            "DeregisterTaskDefinition" => {
                if !text(input, "taskDefinition").contains(':') {
                    return Err(client("The revision is required."));
                }
                let d = self.definition(text(input, "taskDefinition"), scope)?;
                let d = self.change(DEFINITION, text(&d, "taskDefinitionArn"), |d| { d["status"] = json!("INACTIVE"); d["deregisteredAt"] = seconds(); }).unwrap_or(d);
                Ok(json!({"taskDefinition": public(d, false)}))
            }
            "DeleteTaskDefinitions" => {
                let (mut gone, mut lost) = (vec![], vec![]);
                for id in list(&input["taskDefinitions"]).filter_map(Value::as_str) {
                    match self.definition(id, scope) {
                        Ok(mut d) if d["status"] == "INACTIVE" => {
                            self.kv.delete(DEFINITION, text(&d, "taskDefinitionArn"))?;
                            d["status"] = json!("DELETE_IN_PROGRESS");
                            gone.push(public(d, false));
                        }
                        Ok(d) => lost.push(json!({"arn": d["taskDefinitionArn"], "reason": "The specified task definition is still in ACTIVE status. Please deregister the target and try again."})),
                        Err(_) => lost.push(missing(id)),
                    }
                }
                Ok(json!({"taskDefinitions": gone, "failures": lost}))
            }
            "ListTaskDefinitions" => {
                let status = input["status"].as_str().unwrap_or("ACTIVE");
                let mut all: Vec<Value> = self.definitions(scope)?.iter().filter(|d| d["status"] == status && input["familyPrefix"].as_str().is_none_or(|f| d["family"] == f)).map(|d| d["taskDefinitionArn"].clone()).collect();
                if input["sort"] == "DESC" { all.reverse(); }
                page("taskDefinitionArns", all)
            }
            "ListTaskDefinitionFamilies" => {
                let status = input["status"].as_str().unwrap_or("ACTIVE");
                let mut all: Vec<Value> = self.definitions(scope)?.iter().filter(|d| (status == "ALL" || d["status"] == status) && text(d, "family").starts_with(text(input, "familyPrefix"))).map(|d| d["family"].clone()).collect();
                all.dedup();
                page("families", all)
            }

            "RunTask" => {
                let c = self.cluster(&input["cluster"], scope)?;
                if !input["count"].is_null() && !input["count"].as_i64().is_some_and(|n| (1..=10).contains(&n)) {
                    return Err(invalid("count must be between 1 and 10"));
                }
                if let Some(t) = input["clientToken"].as_str() {
                    let same: Vec<_> = self.in_cluster(TASK, &c)?.into_iter().filter(|x| x["ClientToken"] == t).map(|t| public(t, true)).collect();
                    if !same.is_empty() { return Ok(json!({"tasks": same, "failures": []})); }
                }
                let mut run = input.clone();
                if input["launchType"].is_null() && !set(&input["capacityProviderStrategy"]) {
                    run["capacityProviderStrategy"] = c["defaultCapacityProviderStrategy"].clone();
                }
                run["Connect"] = Value::Null;
                Ok(json!({"tasks": self.launch(&c, &run, "", scope)?, "failures": []}))
            }
            "StopTask" => {
                let c = self.cluster(&input["cluster"], scope)?;
                let t = self.find_task(&c, text(input, "task"))?.ok_or_else(|| invalid("The referenced task was not found."))?;
                let t = self.stop(text(&t, "taskArn"), "UserInitiated", input["reason"].as_str().unwrap_or("Task stopped by user")).unwrap_or(t);
                Ok(json!({"task": public(t, false)}))
            }
            "DescribeTasks" => {
                let c = self.cluster(&input["cluster"], scope)?;
                let ids = input["tasks"].as_array().filter(|t| !t.is_empty()).ok_or_else(|| invalid("Tasks cannot be empty."))?;
                let (mut found, mut lost) = (vec![], vec![]);
                for id in ids.iter().filter_map(Value::as_str) {
                    match self.find_task(&c, id)? { Some(t) => found.push(public(t, include.contains(&"TAGS"))), None => lost.push(missing(&format!("{}/{}", text(&c, "clusterArn").replace(":cluster/", ":task/"), last(id)))) }
                }
                Ok(json!({"tasks": found, "failures": lost}))
            }
            "ListTasks" => {
                let c = self.cluster(&input["cluster"], scope)?;
                let service = match input["serviceName"].as_str() {
                    Some(n) => Some(self.service(&c, n)?.ok_or_else(|| AwsError::new(400, "ServiceNotFoundException", "Service not found."))?),
                    None => None,
                };
                let status = input["desiredStatus"].as_str().unwrap_or("RUNNING");
                let mut all = self.in_cluster(TASK, &c)?;
                all.retain(|t| t["desiredStatus"] == status && service.as_ref().is_none_or(|s| t["group"] == format!("service:{}", text(s, "serviceName")))
                    && input["family"].as_str().is_none_or(|f| t["Definition"]["family"] == f) && input["startedBy"].as_str().is_none_or(|b| t["startedBy"] == b) && input["launchType"].as_str().is_none_or(|l| t["launchType"] == l));
                all.sort_by(|a, b| a["createdAt"].as_f64().partial_cmp(&b["createdAt"].as_f64()).unwrap());
                page("taskArns", all.into_iter().map(|t| t["taskArn"].clone()).collect())
            }
            "ExecuteCommand" => {
                let c = self.cluster(&input["cluster"], scope)?;
                let t = self.find_task(&c, text(input, "task"))?.ok_or_else(|| invalid("The referenced task was not found."))?;
                let name = list(&t["containers"]).find(|x| input["container"].is_null() || x["name"] == input["container"]).and_then(|x| x["Docker"].as_str()).unwrap_or("NAME");
                Err(AwsError::not_implemented(format!("ExecuteCommand (use \"docker exec -it {name} {}\" instead)", input["command"].as_str().unwrap_or("sh"))))
            }

            "CreateService" => self.create_service(input, scope),
            "UpdateService" => self.update_service(input, scope),
            "DeleteService" => self.delete_service(input, scope),
            "DescribeServices" => {
                let c = self.cluster(&input["cluster"], scope)?;
                let (mut found, mut lost) = (vec![], vec![]);
                for id in list(&input["services"]).filter_map(Value::as_str) {
                    match self.service(&c, id)? { Some(s) => found.push(public(s, include.contains(&"TAGS"))), None => lost.push(missing(&format!("{}/{}", text(&c, "clusterArn").replace(":cluster/", ":service/"), last(id)))) }
                }
                Ok(json!({"services": found, "failures": lost}))
            }
            "ListServices" => {
                let c = self.cluster(&input["cluster"], scope)?;
                page("serviceArns", self.in_cluster(SERVICE, &c)?.iter().filter(|s| s["status"] == "ACTIVE" && input["launchType"].as_str().is_none_or(|l| s["launchType"] == l)).map(|s| s["serviceArn"].clone()).collect())
            }

            "TagResource" | "UntagResource" | "ListTagsForResource" => {
                let arn = text(input, "resourceArn");
                let kind = match arn.split(':').nth(5).and_then(|r| r.split('/').next()) { Some("cluster") => CLUSTER, Some("service") => SERVICE, Some("task") => TASK, Some("task-definition") => DEFINITION, _ => return Err(invalid("Invalid identifier: The arn is not a resource that can have tags.")) };
                let v = self.change(kind, arn, |v| {
                    let mut tags = v["tags"].as_array().cloned().unwrap_or_default();
                    tags.retain(|t| !list(&input["tags"]).any(|n| n["key"] == t["key"]) && !list(&input["tagKeys"]).any(|k| *k == t["key"]));
                    tags.extend(list(&input["tags"]).cloned());
                    v["tags"] = json!(tags);
                }).ok_or_else(|| invalid("The specified resource is not found."))?;
                Ok(if op == "ListTagsForResource" { json!({"tags": v["tags"]}) } else { json!({}) })
            }
            "ListContainerInstances" => { self.cluster(&input["cluster"], scope)?; Ok(json!({"containerInstanceArns": []})) }
            "DescribeCapacityProviders" => {
                let arn = |n: &str| format!("arn:aws:ecs:{}:{}:capacity-provider/{n}", scope.region, scope.account());
                let all: Vec<Value> = ["FARGATE", "FARGATE_SPOT"].iter().map(|n| json!({"capacityProviderArn": arn(n), "name": n, "status": "ACTIVE", "tags": []})).collect();
                Ok(json!({"capacityProviders": all, "failures": []}))
            }
            "PutAccountSetting" | "PutAccountSettingDefault" => {
                let s = json!({"name": input["name"], "value": input["value"], "principalArn": format!("arn:aws:iam::{}:root", scope.account()), "type": "user"});
                self.kv.put(SETTING, &format!("{} {} {}", scope.account(), scope.region, text(input, "name")), &s)?;
                Ok(json!({"setting": s}))
            }
            "ListAccountSettings" => page("settings", self.kv.list(SETTING)?.into_iter().filter(|s| input["name"].as_str().is_none_or(|n| s["name"] == n)).collect()),
            _ => Err(AwsError::not_implemented(format!("ecs:{op}"))),
        }
    }

    /// What containers read from the address in `ECS_CONTAINER_METADATA_URI_V4`.
    pub fn metadata(&self, path: &str) -> Response<Body> {
        let mut p = path.split('/').filter(|s| !s.is_empty());
        let (id, more) = (p.next().unwrap_or(""), p.collect::<Vec<_>>().join("/"));
        let task = id.split_once('-').and_then(|(task, n)| {
            let t = self.kv.list(TASK).ok()?.into_iter().find(|t| text(t, "taskArn").ends_with(&format!("/{task}")))?;
            Some((t, n.parse::<usize>().ok()?))
        });
        let Some((t, n)) = task.filter(|_| matches!(more.as_str(), "" | "task" | "taskWithTags")) else {
            return Response::builder().status(404).body(Body::from("Not found")).unwrap();
        };
        let time = |v: &Value| v.as_f64().map(|s| crate::util::iso((s * 1000.0) as i64));
        let one = |c: &Value| json!({"DockerId": c["runtimeId"], "Name": c["name"], "DockerName": c["Docker"], "Image": c["image"], "ImageID": c["ImageId"], "DesiredStatus": t["desiredStatus"], "KnownStatus": c["lastStatus"], "CreatedAt": time(&t["createdAt"]), "StartedAt": time(&t["startedAt"]), "Type": "NORMAL", "ContainerARN": c["containerArn"],
            "Limits": {"CPU": c["cpu"].as_str().and_then(|c| c.parse::<i64>().ok())}, "Labels": {"com.amazonaws.ecs.cluster": t["clusterArn"], "com.amazonaws.ecs.container-name": c["name"], "com.amazonaws.ecs.task-arn": t["taskArn"], "com.amazonaws.ecs.task-definition-family": t["Definition"]["family"], "com.amazonaws.ecs.task-definition-version": t["Definition"]["revision"].to_string()},
            "Networks": [{"NetworkMode": t["Definition"]["networkMode"], "IPv4Addresses": list(&c["networkInterfaces"]).map(|n| n["privateIpv4Address"].clone()).collect::<Vec<_>>()}]});
        let number = |v: &Value| v.as_str().and_then(|c| c.parse::<f64>().ok());
        let v = if more.is_empty() { one(&t["containers"][n]) } else {
            json!({"Cluster": t["clusterArn"], "TaskARN": t["taskArn"], "Family": t["Definition"]["family"], "Revision": t["Definition"]["revision"].to_string(), "DesiredStatus": t["desiredStatus"], "KnownStatus": t["lastStatus"], "LaunchType": t["launchType"], "AvailabilityZone": t["availabilityZone"],
                "Limits": {"CPU": number(&t["cpu"]).map(|c| c / 1024.0), "Memory": number(&t["memory"])}, "PullStartedAt": time(&t["pullStartedAt"]), "PullStoppedAt": time(&t["pullStoppedAt"]), "Containers": list(&t["containers"]).map(one).collect::<Vec<_>>(), "TaskTags": if more == "task" { Value::Null } else { list(&t["tags"]).map(|t| (text(t, "key").to_string(), t["value"].clone())).collect::<Map<_, _>>().into() }})
        };
        Response::builder().header("content-type", "application/json").body(Body::from(v.to_string())).unwrap()
    }

    /// The last output of one container, for the web interface.
    pub async fn output(&self, task: &str, name: &str) -> std::result::Result<Value, String> {
        let t = self.kv.get(TASK, task).map_err(|e| e.message)?.ok_or("This task no longer exists")?;
        let c = list(&t["containers"]).find(|c| c["name"] == name).ok_or("This task has no such container")?;
        let logs = match c["Output"].as_str() {
            Some(o) => o.to_string(),
            None if c["runtimeId"].is_null() => String::new(),
            None => self.containers.docker.logs(text(c, "runtimeId"), 300).await?,
        };
        Ok(json!({"logs": logs, "docker": c["Docker"]}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sizes() {
        assert!(fargate_size(256, 512) && fargate_size(1024, 3072) && !fargate_size(256, 4096) && !fargate_size(300, 512) && !fargate_size(512, 1500));
        assert_eq!((size(&json!(".5 vCPU"), "vcpu"), size(&json!("1 GB"), "gb"), size(&json!("512"), "gb"), size(&json!("x"), "gb")), (Some(512), Some(1024), Some(512), None));
    }
}
