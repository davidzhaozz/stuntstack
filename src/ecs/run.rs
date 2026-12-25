//! Runs one task: its shared network, its containers in order, and its end.
use super::*;
use crate::{containers::Link, sts};
use std::{collections::BTreeMap, time::{Duration, Instant}};

/// Holds a task's network while its containers come and go. It does nothing and is under 1 MB.
const PAUSE: &str = "registry.k8s.io/pause:3.10";

#[derive(PartialEq, Clone, Copy)]
enum State {
    Waiting,
    Running,
    Exited(i64),
}

struct One {
    spec: Value,
    docker: Option<String>,
    state: State,
    health: String,
    since: Instant,
    /// Where its output goes: region, account, group and stream.
    log: Option<[String; 4]>,
}

#[derive(Default)]
struct Live {
    pause: Option<String>,
    all: Vec<One>,
    volumes: Vec<String>,
}

type End = (&'static str, String);
fn failed(m: impl Into<String>) -> End {
    ("TaskFailedToStart", m.into())
}

/// Private registries on AWS are never contacted; a local image with the same name is used.
fn ecr(image: &str) -> Option<&str> {
    let (host, name) = image.split_once('/')?;
    (host.contains(".dkr.ecr.") && host.ends_with(".amazonaws.com")).then_some(name)
}

impl Ecs {
    fn note(&self, arn: &str, f: impl FnOnce(&mut Value)) {
        let mut before = Value::Null;
        let after = self.change(TASK, arn, |t| {
            before = json!([t["lastStatus"], t["desiredStatus"], list(&t["containers"]).map(|c| c["lastStatus"].clone()).collect::<Vec<_>>()]);
            f(t);
            t["version"] = json!(t["version"].as_i64().unwrap_or(0) + 1);
        });
        let Some(t) = after else { return };
        if before == json!([t["lastStatus"], t["desiredStatus"], list(&t["containers"]).map(|c| c["lastStatus"].clone()).collect::<Vec<_>>()]) {
            return;
        }
        self.wake.notify_one();
        if let Some(e) = self.targets.events.get() {
            let mut detail = public(t.clone(), false);
            for k in ["createdAt", "startedAt", "stoppedAt", "stoppingAt", "pullStartedAt", "pullStoppedAt", "executionStoppedAt", "connectivityAt"] {
                if let Some(s) = detail[k].as_f64() { detail[k] = json!(crate::util::iso((s * 1000.0) as i64)); }
            }
            detail["updatedAt"] = json!(crate::util::iso(now_ms()));
            for c in detail["containers"].as_array_mut().into_iter().flatten() { *c = public(c.take(), false); }
            e.from_service(&format!("arn:aws:events:{}:{}:event-bus/default", text(&t, "Region"), text(&t, "Account")), "aws.ecs", "ECS Task State Change", json!([arn]), detail);
        }
    }

    fn part(&self, arn: &str, n: usize, f: impl FnOnce(&mut Value)) {
        self.note(arn, |t| f(&mut t["containers"][n]));
    }

    /// Returns once the task has been told to stop.
    async fn told(&self, arn: &str, stop: &Notify) {
        loop {
            if self.kv.get(TASK, arn).ok().flatten().is_none_or(|t| t["desiredStatus"] == "STOPPED") {
                return;
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), stop.notified()).await;
        }
    }

    pub(super) async fn run(self: Arc<Self>, arn: String, stop: Arc<Notify>) {
        let mut live = Live::default();
        let end = tokio::select! {
            e = self.attempt(&arn, &mut live) => Some(e),
            _ = self.told(&arn, &stop) => None,
        };
        if self.containers.closing.load(std::sync::atomic::Ordering::Relaxed) {
            return; // The next start records what happened.
        }
        self.containers.settled().await;
        self.finish(&arn, live, end).await;
        lock(&self.tasks).remove(&arn);
        self.wake.notify_one();
    }

    async fn attempt(self: &Arc<Self>, arn: &str, live: &mut Live) -> End {
        match self.go(arn, live).await { Ok(e) | Err(e) => e }
    }

    async fn go(self: &Arc<Self>, arn: &str, live: &mut Live) -> std::result::Result<End, End> {
        let docker = &self.containers.docker;
        let t = self.kv.get(TASK, arn).ok().flatten().ok_or_else(|| failed("The task no longer exists"))?;
        let (def, id) = (&t["Definition"], last(arn));
        let parts = def["containerDefinitions"].as_array().unwrap();
        let link = self.containers.link().await.map_err(failed)?;
        let network = match &link.network { Some(n) => n.clone(), None => self.containers.network().await.map_err(failed)? };
        // Everything that can go wrong before a container starts comes first.
        let mut settings = vec![];
        for (n, c) in parts.iter().enumerate() {
            settings.push(self.environment(&t, c, n, &link).map_err(|e| failed(format!("ResourceInitializationError: {e}")))?);
        }
        self.note(arn, |t| { t["lastStatus"] = json!("PENDING"); t["pullStartedAt"] = seconds(); });
        let arch = def["runtimePlatform"]["cpuArchitecture"].as_str().map(|a| if a == "ARM64" { "arm64" } else { "amd64" });
        let images = futures_util::future::join_all(parts.iter().map(|c| self.image(text(c, "image"), arch))).await;
        for (n, i) in images.iter().enumerate() {
            if let Err(e) = i {
                self.part(arn, n, |c| c["reason"] = json!(format!("CannotPullContainerError: {e}")));
                return Err(failed(format!("CannotPullContainerError: {e}")));
            }
        }
        let mode = def["networkMode"].as_str().unwrap_or("bridge");
        let shared = mode == "awsvpc" || mode == "host";
        self.note(arn, |t| { t["pullStoppedAt"] = seconds(); if mode == "awsvpc" { t["attachments"][0]["status"] = json!("ATTACHING"); } });

        // ---- volumes ----
        let mut disks = BTreeMap::new();
        for v in list(&def["volumes"]) {
            let name = text(v, "name");
            let source = if let Some(p) = v["host"]["sourcePath"].as_str() {
                p.to_string()
            } else {
                let lasting = v["efsVolumeConfiguration"]["fileSystemId"].as_str().map(|f| format!("{f}{}", v["efsVolumeConfiguration"]["rootDirectory"].as_str().unwrap_or("/")))
                    .or_else(|| (v["dockerVolumeConfiguration"]["scope"] == "shared").then(|| name.to_string()));
                let clean = |s: &str| s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect::<String>();
                let disk = match &lasting { Some(l) => format!("stuntstack-kept-{}", clean(l)), None => format!("stuntstack-{}-{}", &id[..12], clean(name)) };
                // Only volumes that end with the task carry our label, since labelled ones are cleared away.
                docker.create_volume(&disk, lasting.is_none().then(|| self.containers.labels("volume", id))).await.map_err(failed)?;
                if lasting.is_none() { live.volumes.push(disk.clone()); }
                disk
            };
            disks.insert(name.to_string(), source);
        }

        // ---- network ----
        let mut aliases: Vec<Vec<String>> = vec![vec![]; parts.len()];
        let sc = &t["Connect"];
        if sc["enabled"] == true {
            for s in list(&sc["services"]) {
                let Some(n) = parts.iter().position(|c| list(&c["portMappings"]).any(|p| p["name"] == s["portName"])) else { continue };
                let name = s["discoveryName"].as_str().unwrap_or(text(s, "portName"));
                aliases[n].push(format!("{name}.{}", last(sc["namespace"].as_str().unwrap_or("local"))));
                aliases[n].extend(list(&s["clientAliases"]).filter_map(|a| a["dnsName"].as_str().map(String::from)));
            }
        }
        let ports = |c: &Value| -> (Value, Value) {
            let (mut open, mut bind) = (json!({}), json!({}));
            for p in list(&c["portMappings"]) {
                let key = format!("{}/{}", p["containerPort"], text(p, "protocol"));
                // Fixed host ports are kept where the definition asks for them; on Fargate every task has its own address.
                let host = if mode == "awsvpc" || p["hostPort"] == 0 { String::new() } else { p["hostPort"].to_string() };
                open[&key] = json!({});
                bind[&key] = json!([{"HostIp": "127.0.0.1", "HostPort": host}]);
            }
            (open, bind)
        };
        if shared {
            docker.ensure_image(PAUSE).await.map_err(|e| failed(format!("The network container could not be downloaded: {e}")))?;
            let (mut open, mut bind) = (json!({}), json!({}));
            for (o, b) in parts.iter().map(&ports) {
                open.as_object_mut().unwrap().extend(o.as_object().unwrap().clone());
                bind.as_object_mut().unwrap().extend(b.as_object().unwrap().clone());
            }
            let mut host = json!({"NetworkMode": network, "PortBindings": bind});
            if let Some(h) = link.settings.get("ExtraHosts") { host["ExtraHosts"] = h.clone(); }
            for c in parts {
                for (k, v) in [("Dns", "dnsServers"), ("DnsSearch", "dnsSearchDomains")] { if set(&c[v]) { host[k] = c[v].clone(); } }
                for s in list(&c["systemControls"]).filter(|s| text(s, "namespace").starts_with("net.")) { host["Sysctls"][text(s, "namespace")] = s["value"].clone(); }
            }
            let spec = json!({"Image": PAUSE, "Labels": self.containers.labels("task", id), "ExposedPorts": open, "HostConfig": host, "NetworkingConfig": {"EndpointsConfig": {&network: {"Aliases": aliases.concat()}}}});
            let p = self.containers.create(format!("stuntstack-ecs-{}-network", &id[..12]), spec).await.map_err(failed)?;
            live.pause = Some(p.clone());
            docker.start(&p).await.map_err(|e| failed(format!("ResourceInitializationError: {e}")))?;
            let i = docker.inspect_started(&p).await.map_err(failed)?;
            self.addresses(arn, &t, &i, &network, None);
        }

        // ---- containers ----
        for (c, env) in parts.iter().zip(settings) {
            let mut spec = c.clone();
            spec["Env"] = json!(env);
            live.all.push(One { spec, docker: None, state: State::Waiting, health: "UNKNOWN".into(), since: Instant::now(), log: None });
        }
        let begun = Instant::now();
        let mut up = false;
        loop {
            for n in 0..live.all.len() {
                if live.all[n].state != State::Waiting {
                    continue;
                }
                let mut ready = true;
                let links = list(&live.all[n].spec["links"]).filter_map(Value::as_str).map(|l| (l.split(':').next().unwrap_or(l).to_string(), "START".to_string())).collect::<Vec<_>>();
                let shares = list(&live.all[n].spec["volumesFrom"]).map(|v| (text(v, "sourceContainer").to_string(), "START".to_string())).collect::<Vec<_>>();
                for (to, how) in list(&live.all[n].spec["dependsOn"]).map(|d| (text(d, "containerName").to_string(), text(d, "condition").to_string())).chain(links).chain(shares) {
                    let Some(o) = live.all.iter().find(|o| o.spec["name"] == to.as_str()) else { continue };
                    ready &= match (how.as_str(), o.state) {
                        ("START", s) => s != State::Waiting,
                        ("COMPLETE", State::Exited(_)) | ("SUCCESS", State::Exited(0)) => true,
                        ("SUCCESS", State::Exited(code)) => return Err(failed(format!("dependency container '{to}' exited with code {code}, but '{}' needs it to succeed", text(&live.all[n].spec, "name")))),
                        ("HEALTHY", State::Running) => o.health == "HEALTHY",
                        ("HEALTHY", State::Exited(_)) => return Err(failed(format!("dependency container '{to}' stopped before it was healthy"))),
                        _ => false,
                    };
                    let limit = o.spec["startTimeout"].as_u64().unwrap_or(180);
                    if !ready && how != "START" && o.state != State::Waiting && (o.since.elapsed().as_secs() > limit || o.health == "UNHEALTHY") {
                        return Err(failed(format!("dependency container '{to}' did not become {how} in time")));
                    }
                }
                if ready {
                    self.begin(arn, &t, n, live, &disks, &network, &aliases[n], (shared, &link, &ports)).await?;
                }
            }
            for n in 0..live.all.len() {
                let Some(id) = live.all[n].docker.clone().filter(|_| live.all[n].state == State::Running) else { continue };
                let i = docker.inspect(&id).await.unwrap_or(json!({"State": {"Running": false, "ExitCode": 137}}));
                if let Some(h) = i["State"]["Health"]["Status"].as_str() {
                    let h = match h { "healthy" => "HEALTHY", "unhealthy" => "UNHEALTHY", _ => "UNKNOWN" };
                    if live.all[n].health != h {
                        live.all[n].health = h.into();
                        let task = { let checked: Vec<_> = live.all.iter().filter(|o| o.spec["essential"] == true && !o.spec["healthCheck"].is_null()).map(|o| o.health.as_str()).collect(); if checked.contains(&"UNHEALTHY") { "UNHEALTHY" } else if checked.is_empty() || checked.contains(&"UNKNOWN") { "UNKNOWN" } else { "HEALTHY" } };
                        self.note(arn, |t| { t["containers"][n]["healthStatus"] = json!(h); t["healthStatus"] = json!(task); });
                        self.wake.notify_one();
                    }
                }
                if i["State"]["Running"] == true {
                    continue;
                }
                if self.containers.closing.load(std::sync::atomic::Ordering::Relaxed) {
                    return Err(failed("The emulator is stopping"));
                }
                let code = i["State"]["ExitCode"].as_i64().unwrap_or(0);
                // A restart policy keeps a container going without ending its task.
                let p = &live.all[n].spec["restartPolicy"];
                if p["enabled"] == true && !list(&p["ignoredExitCodes"]).any(|c| *c == code) && live.all[n].since.elapsed().as_secs() >= p["restartAttemptPeriod"].as_u64().unwrap_or(300) {
                    live.all[n].since = Instant::now();
                    if docker.start(&id).await.is_ok() {
                        let ended = i["State"]["FinishedAt"].as_str().and_then(|t| time::OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339).ok()).map_or("0".into(), |t| format!("{}.{:09}", t.unix_timestamp(), t.nanosecond()));
                        self.record(&live.all[n], &ended);
                        continue;
                    }
                }
                live.all[n].state = State::Exited(code);
                let oom = i["State"]["OOMKilled"] == true;
                self.ended(arn, n, &id, code, oom).await;
                if live.all[n].spec["essential"] == true {
                    return Ok(("EssentialContainerExited", "Essential container in task exited".into()));
                }
            }
            if !up && live.all.iter().all(|o| o.state != State::Waiting) {
                up = true;
                self.note(arn, |t| { t["lastStatus"] = json!("RUNNING"); t["startedAt"] = seconds(); t["connectivity"] = json!("CONNECTED"); t["connectivityAt"] = seconds(); });
                self.join(arn);
            }
            // Quick at first, then calm: tasks can run for days.
            tokio::time::sleep(Duration::from_millis(if begun.elapsed().as_secs() < 30 { 100 } else { 500 })).await;
        }
    }

    async fn ended(&self, arn: &str, n: usize, id: &str, code: i64, oom: bool) {
        let output = self.containers.docker.logs(id, 300).await.unwrap_or_default();
        self.part(arn, n, |c| {
            (c["lastStatus"], c["exitCode"], c["Output"]) = (json!("STOPPED"), json!(code), json!(output));
            if oom { c["reason"] = json!("OutOfMemoryError: Container killed due to memory usage"); }
        });
    }

    async fn image(&self, image: &str, arch: Option<&str>) -> std::result::Result<String, String> {
        let docker = &self.containers.docker;
        if docker.has_image(image).await? {
            return Ok(image.into());
        }
        if let Some(name) = ecr(image) {
            return if docker.has_image(name).await? { Ok(name.into()) } else { Err(format!("{image} is a private registry on AWS, which this emulator does not contact. Build the image here first: docker build -t {name} .")) };
        }
        docker.pull(image, arch).await?;
        Ok(image.into())
    }

    /// The environment of one container: ours first, then its files, values and secrets.
    fn environment(&self, t: &Value, c: &Value, n: usize, link: &Link) -> std::result::Result<Vec<String>, String> {
        let (region, account, id) = (text(t, "Region"), text(t, "Account"), last(text(t, "taskArn")));
        let scope = Scope::new("", region, "ecs").with_account(account);
        let role = t["Definition"]["taskRoleArn"].as_str().unwrap_or("");
        let who = format!("arn:aws:sts::{account}:assumed-role/{}/{id}", if role.is_empty() { "ecs-task" } else { last(role) });
        let keys = sts::credentials(&self.kv, account, &who, &format!("AROALOCAL:{id}"), 12 * 3600).map_err(|e| e.message)?;
        let base = format!("http://{}:{}", link.host, self.containers.port);
        let mut env = BTreeMap::from([
            ("AWS_ENDPOINT_URL".to_string(), base.clone()),
            ("BEDROCK_AGENTCORE_DP_ENDPOINT".into(), base.clone()),
            ("BEDROCK_AGENTCORE_CP_ENDPOINT".into(), base.clone()),
            ("AWS_REGION".into(), region.into()),
            ("AWS_DEFAULT_REGION".into(), region.into()),
            ("AWS_ACCESS_KEY_ID".into(), text(&keys, "AccessKeyId").into()),
            ("AWS_SECRET_ACCESS_KEY".into(), text(&keys, "SecretAccessKey").into()),
            ("AWS_SESSION_TOKEN".into(), text(&keys, "SessionToken").into()),
            ("AWS_EXECUTION_ENV".into(), if t["launchType"] == "FARGATE" { "AWS_ECS_FARGATE".into() } else { "AWS_ECS_EC2".into() }),
            ("AWS_XRAY_DAEMON_ADDRESS".into(), format!("{}:{}", link.host, self.containers.xray_port)),
            ("ECS_CONTAINER_METADATA_URI_V4".into(), format!("{base}/_ecs/v4/{id}-{n}")),
            ("ECS_CONTAINER_METADATA_URI".into(), format!("{base}/_ecs/v4/{id}-{n}")),
        ]);
        for f in list(&c["environmentFiles"]) {
            let path = text(f, "value").strip_prefix("arn:aws:s3:::").ok_or("environmentFiles need the ARN of an S3 object")?;
            let (bucket, key) = path.split_once('/').ok_or("environmentFiles need the ARN of an S3 object")?;
            let o = self.s3.find(bucket, key, None).map_err(|e| format!("failed to download env files: {}: {}", text(f, "value"), e.message))?;
            let body = std::fs::read_to_string(self.s3.blob_path(&o.blob)).map_err(|e| e.to_string())?;
            for (k, v) in body.lines().map(str::trim).filter(|l| !l.starts_with('#')).filter_map(|l| l.split_once('=')) {
                env.insert(k.into(), link.local(v));
            }
        }
        for e in list(&c["environment"]) {
            env.insert(text(e, "name").into(), link.local(text(e, "value")));
        }
        for s in list(&c["secrets"]) {
            env.insert(text(s, "name").into(), link.local(&self.secret(text(s, "valueFrom"), &scope)?));
        }
        Ok(env.into_iter().map(|(k, v)| format!("{k}={v}")).collect())
    }

    /// Reads `arn:aws:secretsmanager:...:secret:name[:json-key:stage:version]`, or a parameter's name or ARN.
    fn secret(&self, from: &str, scope: &Scope) -> std::result::Result<String, String> {
        let lost = |e: AwsError| format!("unable to pull secrets or registry auth: {from}: {}", e.message);
        if from.starts_with("arn:aws:secretsmanager:") {
            let p: Vec<&str> = from.split(':').collect();
            let mut ask = json!({"SecretId": p[..p.len().min(7)].join(":")});
            for (i, k) in [(8, "VersionStage"), (9, "VersionId")] {
                if let Some(v) = p.get(i).filter(|v| !v.is_empty()) { ask[k] = json!(v); }
            }
            let v = self.secrets.call("GetSecretValue", &ask, scope).map_err(lost)?;
            let whole = text(&v, "SecretString");
            return match p.get(7).filter(|k| !k.is_empty()) {
                None => Ok(whole.into()),
                Some(k) => serde_json::from_str::<Value>(whole).ok().and_then(|v| v.get(k).map(|v| v.as_str().map_or(v.to_string(), String::from))).ok_or(format!("retrieved secret from Secrets Manager did not contain json key {k}")),
            };
        }
        let name = from.split_once(":parameter/").map_or(from.to_string(), |(_, n)| if n.contains('/') { format!("/{n}") } else { n.to_string() });
        let ask = |n: &str| self.ssm.call("GetParameter", &json!({"Name": n, "WithDecryption": true}), scope);
        let v = ask(&name).or_else(|e| if from.starts_with("arn:") { ask(&format!("/{}", name.trim_start_matches('/'))) } else { Err(e) }).map_err(lost)?;
        Ok(text(&v["Parameter"], "Value").into())
    }

    #[allow(clippy::too_many_arguments)]
    async fn begin(self: &Arc<Self>, arn: &str, t: &Value, n: usize, live: &mut Live, disks: &BTreeMap<String, String>, network: &str, aliases: &[String], (shared, link, ports): (bool, &Link, &(dyn Fn(&Value) -> (Value, Value) + Sync))) -> std::result::Result<(), End> {
        let docker = &self.containers.docker;
        let (id, def) = (last(arn), &t["Definition"]);
        let docker_name = |name: &str| format!("stuntstack-ecs-{}-{name}", &id[..12]);
        let c = &live.all[n].spec;
        let name = text(c, "name").to_string();
        let cant = |e: String| failed(format!("CannotStartContainerError: {e}"));
        let image = self.image(text(c, "image"), None).await.map_err(failed)?;
        let task_memory = def["memory"].as_str().and_then(|m| m.parse::<i64>().ok());
        let mut host = json!({"Init": c["linuxParameters"]["initProcessEnabled"] == true, "ReadonlyRootfs": c["readonlyRootFilesystem"] == true, "Privileged": c["privileged"] == true, "Binds": [], "Tmpfs": {}});
        if let Some(m) = c["memory"].as_i64().or(task_memory) { host["Memory"] = json!(m << 20); host["MemorySwap"] = json!(m << 20); }
        if let Some(m) = c["memoryReservation"].as_i64() { host["MemoryReservation"] = json!(m << 20); }
        if let Some(u) = def["cpu"].as_str().and_then(|c| c.parse::<i64>().ok()) { host["NanoCpus"] = json!(u * 1_000_000_000 / 1024); }
        if c["cpu"].as_i64().is_some_and(|c| c > 1) { host["CpuShares"] = c["cpu"].clone(); }
        for m in list(&c["mountPoints"]) {
            let from = disks.get(text(m, "sourceVolume")).ok_or_else(|| cant("a mount point names an unknown volume".into()))?;
            host["Binds"].as_array_mut().unwrap().push(json!(format!("{from}:{}{}", text(m, "containerPath"), if m["readOnly"] == true { ":ro" } else { "" })));
        }
        for v in list(&c["volumesFrom"]) {
            let from = format!("{}{}", docker_name(text(v, "sourceContainer")), if v["readOnly"] == true { ":ro" } else { "" });
            if host["VolumesFrom"].is_null() { host["VolumesFrom"] = json!([]); }
            host["VolumesFrom"].as_array_mut().unwrap().push(json!(from));
        }
        let lp = &c["linuxParameters"];
        for (to, from) in [("CapAdd", &lp["capabilities"]["add"]), ("CapDrop", &lp["capabilities"]["drop"]), ("SecurityOpt", &c["dockerSecurityOptions"])] {
            if set(from) { host[to] = from.clone(); }
        }
        if let Some(s) = lp["sharedMemorySize"].as_i64() { host["ShmSize"] = json!(s << 20); }
        for f in list(&lp["tmpfs"]) {
            let more: String = list(&f["mountOptions"]).filter_map(Value::as_str).map(|o| format!(",{o}")).collect();
            host["Tmpfs"][text(f, "containerPath")] = json!(format!("size={}m{more}", f["size"]));
        }
        if set(&c["ulimits"]) {
            host["Ulimits"] = list(&c["ulimits"]).map(|u| json!({"Name": u["name"], "Soft": u["softLimit"], "Hard": u["hardLimit"]})).collect();
        }
        for s in list(&c["systemControls"]).filter(|s| !shared || !text(s, "namespace").starts_with("net.")) { host["Sysctls"][text(s, "namespace")] = s["value"].clone(); }
        let mut spec = json!({"Image": image, "Env": c["Env"], "Tty": c["pseudoTerminal"] == true, "OpenStdin": c["interactive"] == true});
        let mut labels = self.containers.labels("task", id);
        for (k, v) in [("com.amazonaws.ecs.task-arn", json!(arn)), ("com.amazonaws.ecs.container-name", json!(name)), ("com.amazonaws.ecs.task-definition-family", def["family"].clone())] { labels[k] = v; }
        labels.as_object_mut().unwrap().extend(c["dockerLabels"].as_object().cloned().unwrap_or_default());
        spec["Labels"] = labels;
        for (to, from) in [("Entrypoint", "entryPoint"), ("Cmd", "command"), ("User", "user"), ("WorkingDir", "workingDirectory")] {
            if set(&c[from]) { spec[to] = c[from].clone(); }
        }
        if set(&c["healthCheck"]) {
            let (h, ns) = (&c["healthCheck"], 1_000_000_000i64);
            // Docker makes its first check only after a whole interval. A start period of that length lets it
            // look every second until then, so healthy containers are noticed at once.
            // One string is a shell command, as it is in Docker.
            let test = if list(&h["command"]).next().is_some_and(|f| ["CMD", "CMD-SHELL", "NONE"].contains(&f.as_str().unwrap_or(""))) { h["command"].clone() } else { json!([json!("CMD"), h["command"].clone()].iter().flat_map(|v| v.as_array().cloned().unwrap_or(vec![v.clone()])).collect::<Vec<_>>()) };
            spec["Healthcheck"] = json!({"Test": test, "Interval": h["interval"].as_i64().unwrap_or(30) * ns, "Timeout": h["timeout"].as_i64().unwrap_or(5) * ns, "Retries": h["retries"].as_i64().unwrap_or(3), "StartPeriod": h["startPeriod"].as_i64().unwrap_or(0).max(h["interval"].as_i64().unwrap_or(30)) * ns, "StartInterval": ns});
        }
        if shared {
            host["NetworkMode"] = json!(format!("container:{}", live.pause.as_deref().unwrap_or("")));
            if !link.settings["ExtraHosts"].is_null() { host.as_object_mut().unwrap().shift_remove("ExtraHosts"); }
        } else if def["networkMode"] == "none" {
            host["NetworkMode"] = json!("none");
        } else {
            let (open, bind) = ports(c);
            (spec["ExposedPorts"], host["PortBindings"], host["NetworkMode"]) = (open, bind, json!(network));
            spec["NetworkingConfig"] = json!({"EndpointsConfig": {network: {"Aliases": aliases, "Links": list(&c["links"]).filter_map(Value::as_str).map(|l| { let (a, b) = l.split_once(':').unwrap_or((l, l)); format!("{}:{b}", docker_name(a)) }).collect::<Vec<_>>()}}});
            for (k, v) in [("Dns", "dnsServers"), ("DnsSearch", "dnsSearchDomains")] { if set(&c[v]) { host[k] = c[v].clone(); } }
            if set(&c["hostname"]) { spec["Hostname"] = c["hostname"].clone(); }
            let mut hosts = link.settings["ExtraHosts"].as_array().cloned().unwrap_or_default();
            hosts.extend(list(&c["extraHosts"]).map(|h| json!(format!("{}:{}", text(h, "hostname"), text(h, "ipAddress")))));
            if !hosts.is_empty() { host["ExtraHosts"] = json!(hosts); }
        }
        spec["HostConfig"] = host;

        let log = &c["logConfiguration"];
        let group = (log["logDriver"] == "awslogs").then(|| {
            let o = &log["options"];
            let stream = o["awslogs-stream-prefix"].as_str().map(|p| format!("{p}/{name}/{id}"));
            (text(o, "awslogs-group").to_string(), stream, o["awslogs-region"].as_str().unwrap_or(text(t, "Region")).to_string(), o["awslogs-create-group"] == "true")
        });
        if let Some((g, _, region, make)) = &group && !make && !self.logs.has(region, text(t, "Account"), g) {
            return Err(failed(format!("ResourceInitializationError: failed to validate logger args: create stream has been retried 1 times: failed to create Cloudwatch log stream: ResourceNotFoundException: The specified log group does not exist. : exit status 1 (log group {g})")));
        }
        let made = self.containers.create(docker_name(&name), spec).await.map_err(|e| failed(format!("CannotCreateContainerError: {e}")))?;
        live.all[n].docker = Some(made.clone());
        if let Err(e) = docker.start(&made).await {
            self.part(arn, n, |c| c["reason"] = json!(format!("CannotStartContainerError: {e}")));
            return Err(cant(e));
        }
        (live.all[n].state, live.all[n].since) = (State::Running, Instant::now());
        let i = docker.inspect_started(&made).await.unwrap_or_default();
        self.part(arn, n, |c| for (k, v) in [("runtimeId", json!(made)), ("Docker", json!(docker_name(&name))), ("lastStatus", json!("RUNNING")), ("ImageId", i["Image"].clone()), ("imageDigest", i["Image"].clone())] { c[k] = v; });
        if !shared { self.addresses(arn, t, &i, network, Some(n)); }

        if let Some((g, stream, region, _)) = group {
            live.all[n].log = Some([region, text(t, "Account").into(), g, stream.unwrap_or(made.clone())]);
            self.record(&live.all[n], "0");
        }
        Ok(())
    }

    /// Sends what a container prints to CloudWatch Logs, from a time in seconds.
    fn record(self: &Arc<Self>, o: &One, since: &str) {
        let (Some([region, account, group, stream]), Some(id)) = (o.log.clone(), o.docker.clone()) else { return };
        let (me, since, logs) = (self.clone(), since.to_string(), self.logs.clone());
        let (out, mut lines) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move { let _ = me.containers.docker.follow_from(&id, &since, |l| { let _ = out.send((now_ms(), l)); }).await; });
        tokio::spawn(async move {
            let mut some = vec![];
            while lines.recv_many(&mut some, 500).await > 0 {
                tokio::task::block_in_place(|| logs.write(&region, &account, &group, &stream, &some));
                some.clear();
            }
        });
    }

    /// Records where a task's ports can be reached, inside Docker and from this computer.
    fn addresses(&self, arn: &str, t: &Value, i: &Value, network: &str, only: Option<usize>) {
        let ip = i["NetworkSettings"]["Networks"][network]["IPAddress"].as_str().unwrap_or("").to_string();
        let vpc = t["Definition"]["networkMode"] == "awsvpc";
        self.note(arn, |t| {
            let id = text(&t["attachments"][0], "id").to_string();
            if vpc {
                t["attachments"][0]["status"] = json!("ATTACHED");
                let details = t["attachments"][0]["details"].as_array_mut().unwrap();
                details.truncate(1);
                for (k, v) in [("networkInterfaceId", format!("eni-{}", &id.replace('-', "")[..17])), ("macAddress", i["NetworkSettings"]["Networks"][network]["MacAddress"].as_str().unwrap_or("").into()), ("privateDnsName", format!("ip-{}.ec2.internal", ip.replace('.', "-"))), ("privateIPv4Address", ip.clone())] {
                    details.push(json!({"name": k, "value": v}));
                }
            }
            let parts = t["Definition"]["containerDefinitions"].clone();
            for (n, c) in t["containers"].as_array_mut().unwrap().iter_mut().enumerate().filter(|(n, _)| only.is_none_or(|o| o == *n)) {
                if vpc { c["networkInterfaces"] = json!([{"attachmentId": id, "privateIpv4Address": ip}]); }
                c["Ip"] = json!(ip);
                c["networkBindings"] = list(&parts[n]["portMappings"]).filter_map(|p| {
                    let at = i["NetworkSettings"]["Ports"][format!("{}/{}", p["containerPort"], text(p, "protocol"))][0]["HostPort"].as_str()?.parse::<u16>().ok()?;
                    Some(json!({"bindIP": "127.0.0.1", "containerPort": p["containerPort"], "hostPort": at, "protocol": p["protocol"]}))
                }).collect();
            }
        });
    }

    /// Adds a started task to its service's load balancers.
    fn join(&self, arn: &str) {
        let Some(t) = self.kv.get(TASK, arn).ok().flatten() else { return };
        let Some(name) = text(&t, "group").strip_prefix("service:") else { return };
        let Ok(Some(s)) = self.kv.get(SERVICE, &format!("{}/{name}", text(&t, "clusterArn").replace(":cluster/", ":service/"))) else { return };
        for l in list(&s["loadBalancers"]) {
            let Some(c) = list(&t["containers"]).find(|c| c["name"] == l["containerName"]) else { continue };
            let port = l["containerPort"].as_u64().unwrap_or(0);
            let near = if self.containers.in_container { Some(format!("{}:{port}", text(c, "Ip"))) } else { list(&c["networkBindings"]).find(|b| b["containerPort"] == port).map(|b| format!("127.0.0.1:{}", b["hostPort"])) };
            if let Some(near) = near { self.elb.attach(text(l, "targetGroupArn"), arn, text(c, "Ip"), port, &near); }
        }
    }

    async fn finish(&self, arn: &str, live: Live, end: Option<End>) {
        let docker = &self.containers.docker;
        self.elb.detach(arn);
        self.note(arn, |t| {
            if let (Some((code, why)), true) = (&end, t["desiredStatus"] != "STOPPED") {
                (t["stopCode"], t["stoppedReason"], t["stoppingAt"]) = (json!(code), json!(why), seconds());
            }
            (t["desiredStatus"], t["lastStatus"]) = (json!("STOPPED"), json!("DEACTIVATING"));
        });
        // The current attempt may have been cut off while a container was being made.
        let mut left: Vec<usize> = (0..live.all.len()).filter(|n| live.all[*n].docker.is_some() && !matches!(live.all[*n].state, State::Exited(_))).collect();
        self.note(arn, |t| t["lastStatus"] = json!("STOPPING"));
        let live = &live;
        // Containers stop in the opposite order: first those that nothing else depends on.
        while !left.is_empty() {
            let needed = |n: usize| left.iter().any(|m| list(&live.all[*m].spec["dependsOn"]).any(|d| d["containerName"] == live.all[n].spec["name"]));
            let (now, later): (Vec<usize>, Vec<usize>) = left.iter().partition(|n| !needed(**n));
            futures_util::future::join_all(now.iter().map(|n| async move {
                let (o, id) = (&live.all[*n], live.all[*n].docker.as_deref().unwrap_or(""));
                let _ = docker.stop(id, o.spec["stopTimeout"].as_u64().unwrap_or(30).min(120)).await;
                let i = docker.inspect(id).await.unwrap_or_default();
                self.ended(arn, *n, id, i["State"]["ExitCode"].as_i64().unwrap_or(137), i["State"]["OOMKilled"] == true).await;
            }).collect::<Vec<_>>()).await;
            left = later;
        }
        self.note(arn, |t| { t["lastStatus"] = json!("DEPROVISIONING"); t["executionStoppedAt"] = seconds(); });
        // Log readers get a moment to finish before the containers go.
        tokio::time::sleep(Duration::from_millis(150)).await;
        for id in docker.labelled(&format!("stuntstack.task={}", last(arn))).await.unwrap_or_default() {
            let _ = docker.remove(&id).await;
        }
        for v in &live.volumes { let _ = docker.remove_volume(v).await; }
        self.note(arn, |t| {
            (t["lastStatus"], t["stoppedAt"]) = (json!("STOPPED"), seconds());
            if t["attachments"][0].is_object() { t["attachments"][0]["status"] = json!("DELETED"); }
            for c in t["containers"].as_array_mut().unwrap() { (c["lastStatus"], c["networkBindings"]) = (json!("STOPPED"), json!([])); }
        });
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn private_images() {
        assert_eq!(super::ecr("123456789012.dkr.ecr.us-east-1.amazonaws.com/team/app:1"), Some("team/app:1"));
        assert_eq!(super::ecr("public.ecr.aws/x/y"), None);
        assert_eq!(super::ecr("nginx"), None);
    }
}
