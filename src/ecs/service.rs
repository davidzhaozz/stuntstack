//! Services: keeps the wanted number of tasks running and replaces them during deployments.
use super::*;
use std::time::Duration;

/// Services keep trying, but wait longer after each failure.
fn pause(failed: i64) -> f64 {
    if failed < 3 { 0.0 } else { (2f64).powi((failed - 2).min(6) as i32) }
}
/// How many failed tasks mean that a deployment will not work.
fn threshold(desired: i64) -> i64 {
    ((desired + 1) / 2).clamp(3, 200)
}

impl Ecs {
    fn check_service(&self, s: &Value, def: &Value) -> Result<()> {
        refuse(s, &["serviceRegistries", "volumeConfigurations", "vpcLatticeConfigurations", "gatewayConnectors"])?;
        if s["deploymentController"]["type"].as_str().is_some_and(|t| t != "ECS") {
            return Err(AwsError::not_implemented("A deployment controller other than ECS"));
        }
        let d = &s["deploymentConfiguration"];
        if d["strategy"].as_str().is_some_and(|t| t != "ROLLING") || d["alarms"]["enable"] == true || set(&d["lifecycleHooks"]) {
            return Err(AwsError::not_implemented("Blue/green, linear and canary deployments, alarms and lifecycle hooks"));
        }
        let ports = |container: &Value| -> Vec<Value> { list(&def["containerDefinitions"]).filter(|c| container.is_null() || c["name"] == *container).flat_map(|c| list(&c["portMappings"]).cloned().collect::<Vec<_>>()).collect() };
        for l in list(&s["loadBalancers"]) {
            if l["targetGroupArn"].is_null() {
                return Err(AwsError::not_implemented("Classic load balancers"));
            }
            if !self.elb.has_group(text(l, "targetGroupArn")) {
                return Err(invalid(format!("The target group with targetGroupArn {} does not exist.", text(l, "targetGroupArn"))));
            }
            if !ports(&l["containerName"]).iter().any(|p| p["containerPort"] == l["containerPort"]) {
                return Err(invalid(format!("The container {} did not have a container port {} defined.", text(l, "containerName"), l["containerPort"])));
            }
        }
        let sc = &s["serviceConnectConfiguration"];
        if sc["enabled"] == true {
            for x in list(&sc["services"]) {
                refuse(x, &["tls", "ingressPortOverride"])?;
                let port = ports(&Value::Null).into_iter().find(|p| p["name"] == x["portName"]).ok_or_else(|| invalid(format!("The portName {} in Service Connect does not exist in the task definition.", text(x, "portName"))))?;
                if list(&x["clientAliases"]).any(|a| a["port"] != port["containerPort"]) {
                    return Err(AwsError::not_implemented(format!("A Service Connect port other than the container's own port {}", port["containerPort"])));
                }
            }
        }
        Ok(())
    }

    fn deployment(s: &Value) -> Value {
        json!({"id": format!("ecs-svc/{}", now_ms() * 1000 + i64::from(uuid::Uuid::new_v4().as_bytes()[0])), "status": "PRIMARY", "taskDefinition": s["taskDefinition"], "desiredCount": s["desiredCount"], "pendingCount": 0, "runningCount": 0, "failedTasks": 0, "createdAt": seconds(), "updatedAt": seconds(),
            "launchType": s["launchType"], "capacityProviderStrategy": s["capacityProviderStrategy"], "platformVersion": s["platformVersion"], "networkConfiguration": s["networkConfiguration"], "serviceConnectConfiguration": s["serviceConnectConfiguration"], "rolloutState": "IN_PROGRESS", "rolloutStateReason": "ECS deployment in progress."})
    }

    pub(super) fn create_service(self: &Arc<Self>, input: &Value, scope: &Scope) -> Result<Value> {
        let c = self.cluster(&input["cluster"], scope)?;
        let name = input["serviceName"].as_str().filter(|n| !n.is_empty() && n.len() <= 255 && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')).ok_or_else(|| invalid("The service name is not valid."))?;
        let def = self.definition(input["taskDefinition"].as_str().ok_or_else(|| invalid("TaskDefinition can not be blank."))?, scope)?;
        if def["status"] != "ACTIVE" {
            return Err(client("TaskDefinition is inactive"));
        }
        self.check_service(input, &def)?;
        if def["networkMode"] == "awsvpc" && !set(&input["networkConfiguration"]["awsvpcConfiguration"]["subnets"]) {
            return Err(invalid("Network Configuration must be provided when networkMode 'awsvpc' is specified."));
        }
        if !input["launchType"].is_null() && set(&input["capacityProviderStrategy"]) {
            return Err(invalid("Specifying both a launch type and capacity provider strategy is not supported. Remove one and try again."));
        }
        let daemon = input["schedulingStrategy"] == "DAEMON";
        let count = if daemon { 1 } else { input["desiredCount"].as_i64().unwrap_or(1) };
        if !(0..=5000).contains(&count) {
            return Err(invalid("desiredCount cannot be negative."));
        }
        let arn = format!("{}/{name}", text(&c, "clusterArn").replace(":cluster/", ":service/"));
        let _guard = lock(&self.lock);
        if self.kv.get(SERVICE, &arn)?.is_some_and(|s| s["status"] != "INACTIVE") {
            return Err(invalid("Creation of service was not idempotent."));
        }
        let mut s = json!({"serviceArn": arn, "serviceName": name, "clusterArn": c["clusterArn"], "loadBalancers": input["loadBalancers"].as_array().cloned().unwrap_or_default(), "serviceRegistries": [], "status": "ACTIVE", "desiredCount": count, "runningCount": 0, "pendingCount": 0,
            "launchType": input["launchType"], "capacityProviderStrategy": input["capacityProviderStrategy"], "platformVersion": input["platformVersion"], "taskDefinition": def["taskDefinitionArn"], "deploymentConfiguration": {"maximumPercent": if daemon { 100 } else { 200 }, "minimumHealthyPercent": if daemon { 0 } else { 100 }},
            "events": [], "createdAt": seconds(), "placementConstraints": [], "placementStrategy": [], "networkConfiguration": input["networkConfiguration"], "healthCheckGracePeriodSeconds": input["healthCheckGracePeriodSeconds"], "schedulingStrategy": input["schedulingStrategy"].as_str().unwrap_or("REPLICA"),
            "deploymentController": {"type": "ECS"}, "tags": input["tags"].as_array().cloned().unwrap_or_default(), "enableECSManagedTags": input["enableECSManagedTags"] == true, "propagateTags": input["propagateTags"].as_str().unwrap_or("NONE"), "enableExecuteCommand": input["enableExecuteCommand"] == true, "serviceConnectConfiguration": input["serviceConnectConfiguration"], "Region": scope.region, "Account": scope.account()});
        if s["launchType"].is_null() && !set(&s["capacityProviderStrategy"]) {
            if set(&c["defaultCapacityProviderStrategy"]) {
                s["capacityProviderStrategy"] = c["defaultCapacityProviderStrategy"].clone();
            } else {
                s["launchType"] = json!(if list(&def["requiresCompatibilities"]).any(|c| c == "FARGATE") { "FARGATE" } else { "EC2" });
            }
        }
        for (k, v) in input["deploymentConfiguration"].as_object().into_iter().flatten() {
            s["deploymentConfiguration"][k] = v.clone();
        }
        s["deployments"] = json!([Self::deployment(&s)]);
        self.kv.put(SERVICE, &arn, &s)?;
        self.wake.notify_one();
        Ok(json!({"service": public(s, true)}))
    }

    pub(super) fn update_service(self: &Arc<Self>, input: &Value, scope: &Scope) -> Result<Value> {
        let c = self.cluster(&input["cluster"], scope)?;
        let old = self.service(&c, text(input, "service"))?.ok_or_else(|| AwsError::new(400, "ServiceNotFoundException", "Service not found."))?;
        if old["status"] != "ACTIVE" {
            return Err(AwsError::new(400, "ServiceNotActiveException", "Service was not ACTIVE."));
        }
        let mut s = old.clone();
        for k in ["desiredCount", "launchType", "capacityProviderStrategy", "platformVersion", "networkConfiguration", "healthCheckGracePeriodSeconds", "loadBalancers", "serviceConnectConfiguration", "enableExecuteCommand", "enableECSManagedTags", "propagateTags"] {
            if !input[k].is_null() { s[k] = input[k].clone(); }
        }
        if set(&input["capacityProviderStrategy"]) { s["launchType"] = Value::Null; }
        for (k, v) in input["deploymentConfiguration"].as_object().into_iter().flatten() {
            s["deploymentConfiguration"][k] = v.clone();
        }
        let def = self.definition(input["taskDefinition"].as_str().unwrap_or(text(&old, "taskDefinition")), scope)?;
        if input["taskDefinition"].is_string() && def["status"] != "ACTIVE" {
            return Err(client("TaskDefinition is inactive"));
        }
        s["taskDefinition"] = def["taskDefinitionArn"].clone();
        let mut whole = s.clone();
        for k in ["serviceRegistries", "volumeConfigurations", "vpcLatticeConfigurations", "deploymentController"] {
            whole[k] = input[k].clone();
        }
        self.check_service(&whole, &def)?;
        if !s["desiredCount"].as_i64().is_some_and(|n| (0..=5000).contains(&n)) {
            return Err(invalid("desiredCount cannot be negative."));
        }
        let fresh = input["forceNewDeployment"] == true || ["taskDefinition", "networkConfiguration", "platformVersion", "launchType", "capacityProviderStrategy", "loadBalancers", "serviceConnectConfiguration", "enableExecuteCommand"].iter().any(|k| s[*k] != old[*k]);
        let s = self.change(SERVICE, text(&old, "serviceArn"), |now| {
            let (deployments, events) = (now["deployments"].take(), now["events"].take());
            (s["deployments"], s["events"]) = (deployments, events);
            if fresh { Self::replace_deployment(&mut s); }
            s["deployments"][0]["desiredCount"] = s["desiredCount"].clone();
            s["deployments"][0]["updatedAt"] = seconds();
            *now = s;
        }).unwrap_or(old);
        self.wake.notify_one();
        Ok(json!({"service": public(s, true)}))
    }

    fn replace_deployment(s: &mut Value) {
        let new = Self::deployment(s);
        let all = s["deployments"].as_array_mut().unwrap();
        for d in all.iter_mut() {
            (d["status"], d["desiredCount"]) = (json!("ACTIVE"), json!(0));
        }
        all.insert(0, new);
    }

    pub(super) fn delete_service(self: &Arc<Self>, input: &Value, scope: &Scope) -> Result<Value> {
        let c = self.cluster(&input["cluster"], scope)?;
        let s = self.service(&c, text(input, "service"))?.ok_or_else(|| AwsError::new(400, "ServiceNotFoundException", "Service not found."))?;
        if s["status"] != "ACTIVE" {
            return Err(AwsError::new(400, "ServiceNotActiveException", "Service was not ACTIVE."));
        }
        if s["desiredCount"] != 0 && input["force"] != true && s["schedulingStrategy"] != "DAEMON" {
            return Err(invalid("The service cannot be stopped while it is scaled above 0."));
        }
        let s = self.change(SERVICE, text(&s, "serviceArn"), |s| { s["status"] = json!("DRAINING"); s["desiredCount"] = json!(0); }).unwrap_or(s);
        self.wake.notify_one();
        Ok(json!({"service": public(s, true)}))
    }

    pub async fn watch(self: Arc<Self>) {
        loop {
            let _ = tokio::time::timeout(Duration::from_millis(500), self.wake.notified()).await;
            tokio::task::block_in_place(|| {
                for s in self.kv.list(SERVICE).unwrap_or_default() {
                    if s["status"] != "INACTIVE" { self.tend(&s); }
                }
                // Stopped tasks can be looked up for an hour, as on AWS.
                for t in self.kv.list(TASK).unwrap_or_default() {
                    if t["stoppedAt"].as_f64().is_some_and(|at| at < now_ms() as f64 / 1000.0 - 3600.0) {
                        let _ = self.kv.delete(TASK, text(&t, "taskArn"));
                    }
                }
            });
        }
    }

    /// Whether a task counts as working: started, healthy, and accepted by its load balancers.
    fn healthy(&self, s: &Value, t: &Value) -> bool {
        let checked = list(&t["Definition"]["containerDefinitions"]).any(|c| c["essential"] == true && !c["healthCheck"].is_null());
        t["lastStatus"] == "RUNNING" && (!checked || t["healthStatus"] == "HEALTHY") && list(&s["loadBalancers"]).all(|l| self.elb.state(text(l, "targetGroupArn"), text(t, "taskArn")).is_some_and(|s| s != "initial" && s != "unhealthy"))
    }
    fn broken(&self, s: &Value, t: &Value) -> bool {
        let grace = s["healthCheckGracePeriodSeconds"].as_f64().unwrap_or(0.0);
        let young = t["startedAt"].as_f64().is_some_and(|at| now_ms() as f64 / 1000.0 < at + grace);
        t["lastStatus"] == "RUNNING" && !young && (t["healthStatus"] == "UNHEALTHY" || list(&s["loadBalancers"]).any(|l| self.elb.state(text(l, "targetGroupArn"), text(t, "taskArn")).as_deref() == Some("unhealthy")))
    }

    fn tend(self: &Arc<Self>, s: &Value) {
        let (arn, name) = (text(s, "serviceArn"), text(s, "serviceName"));
        let scope = &Scope::new("", text(s, "Region"), "ecs").with_account(text(s, "Account"));
        let Ok(all) = self.in_cluster(TASK, s) else { return };
        let group = format!("service:{name}");
        let mine: Vec<&Value> = all.iter().filter(|t| t["group"] == group && t["createdAt"].as_f64() >= s["createdAt"].as_f64()).collect();
        let live: Vec<&&Value> = mine.iter().filter(|t| t["desiredStatus"] == "RUNNING").collect();
        let first = &s["deployments"][0];
        let (id, desired) = (text(first, "id"), s["desiredCount"].as_i64().unwrap_or(0));
        let (new, old): (Vec<&&Value>, Vec<&&Value>) = live.iter().partition(|t| t["startedBy"] == id);
        // A deployment that will not work stops trying.
        let stuck = first["rolloutState"] == "FAILED";
        let failed = mine.iter().filter(|t| t["startedBy"] == id && t["desiredStatus"] == "STOPPED" && (t["stopCode"] == "EssentialContainerExited" || t["stopCode"] == "TaskFailedToStart" || t["Unhealthy"] == true)).collect::<Vec<_>>();
        let latest = failed.iter().filter_map(|t| t["stoppingAt"].as_f64().or(t["stoppedAt"].as_f64())).fold(0.0, f64::max);
        let mut says = vec![];

        for t in live.iter().filter(|t| self.broken(s, t)) {
            self.change(TASK, text(t, "taskArn"), |t| t["Unhealthy"] = json!(true));
            self.stop(text(t, "taskArn"), "ServiceSchedulerInitiated", &format!("Task failed {} health checks", if t["healthStatus"] == "UNHEALTHY" { "container" } else { "ELB" }));
            says.push(format!("(service {name}) (task {}) is unhealthy and will be replaced.", last(text(t, "taskArn"))));
        }
        let percent = |k: &str, default: i64| s["deploymentConfiguration"][k].as_i64().unwrap_or(default);
        let (most, least) = ((desired * percent("maximumPercent", 200) / 100).max(i64::from(desired > 0)), (desired * percent("minimumHealthyPercent", 100) + 99) / 100);
        let start = (desired - new.len() as i64).min(most - live.len() as i64);
        if start > 0 && !stuck && now_ms() as f64 / 1000.0 >= latest + pause(failed.len() as i64) {
            let mut run = json!({"taskDefinition": first["taskDefinition"], "count": start.min(10), "launchType": first["launchType"], "capacityProviderStrategy": first["capacityProviderStrategy"], "networkConfiguration": first["networkConfiguration"], "group": group, "propagateTags": s["propagateTags"], "enableExecuteCommand": s["enableExecuteCommand"], "Connect": first["serviceConnectConfiguration"]});
            if s["propagateTags"] == "SERVICE" { run["tags"] = s["tags"].clone(); }
            if s["enableECSManagedTags"] == true {
                let mut tags = run["tags"].as_array().cloned().unwrap_or_default();
                tags.extend([json!({"key": "aws:ecs:clusterName", "value": last(text(s, "clusterArn"))}), json!({"key": "aws:ecs:serviceName", "value": name})]);
                run["tags"] = json!(tags);
            }
            says.push(match self.launch(s, &run, id, scope) {
                Ok(t) => format!("(service {name}) has started {} tasks: {}.", t.len(), t.iter().map(|t| format!("(task {})", last(text(t, "taskArn")))).collect::<Vec<_>>().join(" ")),
                Err(e) => format!("(service {name}) was unable to place a task. Reason: {}", e.message),
            });
        }
        let good = |t: &&&&Value| self.healthy(s, t);
        let (good_new, good_old) = (new.iter().filter(good).count() as i64, old.iter().filter(good).count() as i64);
        // Old tasks go once enough others work, and those that do not work go at once.
        let mut spare = good_new + good_old - least;
        let mut stop: Vec<&&&Value> = vec![];
        for t in &old {
            if !good(&t) && (good_new >= desired || t["lastStatus"] == "RUNNING") { stop.push(t) } else if spare > 0 && good(&t) { spare -= 1; stop.push(t) }
        }
        stop.extend(new.iter().skip(desired as usize));
        for t in &stop {
            self.stop(text(t, "taskArn"), "ServiceSchedulerInitiated", &format!("Scaling activity initiated by (deployment {id})"));
        }
        if !stop.is_empty() {
            says.push(format!("(service {name}) has stopped {} running tasks: {}.", stop.len(), stop.iter().map(|t| format!("(task {})", last(text(t, "taskArn")))).collect::<Vec<_>>().join(" ")));
        }

        let count = |by: Option<&str>, up: bool| live.iter().filter(|t| by.is_none_or(|b| t["startedBy"] == b) && (t["lastStatus"] == "RUNNING") == up).count();
        let running_old = mine.iter().any(|t| t["startedBy"] != id && t["lastStatus"] != "STOPPED" && t["lastStatus"] != "DEPROVISIONING");
        let breaker = &s["deploymentConfiguration"]["deploymentCircuitBreaker"];
        let mut next = s.clone();
        for d in next["deployments"].as_array_mut().unwrap() {
            let by = text(d, "id").to_string();
            (d["runningCount"], d["pendingCount"]) = (json!(count(Some(&by), true)), json!(count(Some(&by), false)));
        }
        (next["runningCount"], next["pendingCount"]) = (json!(count(None, true)), json!(count(None, false)));
        next["deployments"][0]["failedTasks"] = json!(failed.len());
        if good_new == desired && new.len() as i64 == desired && !running_old {
            next["deployments"].as_array_mut().unwrap().truncate(1);
            if first["rolloutState"] == "IN_PROGRESS" {
                (next["deployments"][0]["rolloutState"], next["deployments"][0]["rolloutStateReason"]) = (json!("COMPLETED"), json!(format!("ECS deployment {id} completed.")));
                next["Good"] = first["taskDefinition"].clone();
                says.push(format!("(service {name}) (deployment {id}) deployment completed."));
            }
            if s["Steady"] != true && s["status"] == "ACTIVE" {
                next["Steady"] = json!(true);
                says.push(format!("(service {name}) has reached a steady state."));
            }
        } else {
            next["Steady"] = json!(false);
        }
        if breaker["enable"] == true && first["rolloutState"] == "IN_PROGRESS" && failed.len() as i64 >= threshold(desired) {
            (next["deployments"][0]["rolloutState"], next["deployments"][0]["rolloutStateReason"]) = (json!("FAILED"), json!("ECS deployment circuit breaker: tasks failed to start."));
            says.push(format!("(service {name}) (deployment {id}) deployment failed: tasks failed to start."));
            if breaker["rollback"] == true && next["Good"].is_string() && next["Good"] != first["taskDefinition"] {
                next["taskDefinition"] = next["Good"].clone();
                Self::replace_deployment(&mut next);
                next["deployments"][0]["rolloutStateReason"] = json!(format!("ECS deployment circuit breaker: rolling back to deploymentId {id}."));
                says.push(format!("(service {name}) rolling back to {}.", last(text(&next, "taskDefinition"))));
            }
        }
        if s["status"] == "DRAINING" && mine.iter().all(|t| t["lastStatus"] == "STOPPED") {
            (next["status"], next["deployments"]) = (json!("INACTIVE"), json!([]));
        }
        for m in says {
            let events = next["events"].as_array_mut().unwrap();
            events.insert(0, json!({"id": uuid::Uuid::new_v4().to_string(), "createdAt": seconds(), "message": m}));
            events.truncate(100);
        }
        if next != *s {
            self.change(SERVICE, arn, |now| {
                // A request may have changed the service in the meantime. Then the next round looks again.
                if now["deployments"][0]["id"] == s["deployments"][0]["id"] && now["desiredCount"] == s["desiredCount"] && now["status"] == s["status"] {
                    let tags = now["tags"].take();
                    *now = next;
                    now["tags"] = tags;
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn waits() {
        assert_eq!((pause(0), pause(3), pause(20)), (0.0, 2.0, 64.0));
        assert_eq!((threshold(1), threshold(10), threshold(1000)), (3, 5, 200));
    }
}
