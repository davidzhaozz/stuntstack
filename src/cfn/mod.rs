//! CloudFormation: reads a template and makes its resources with this emulator's other services.
mod catalog;
mod engine;
mod resources;
mod sam;
mod template;

use crate::{Scope, containers::Containers, ecr::Ecr, error::{AwsError, Result, err}, kv::Kv, own::Own, query, util::{iso, now_ms}};
use axum::{body::{Body, to_bytes}, http::{Request, Response}};
use resources::{object_path, s3_place};
use serde_json::{Map, Value, json};
use std::{collections::{BTreeMap, BTreeSet, HashMap}, sync::{Arc, Mutex, MutexGuard, atomic::{AtomicBool, AtomicU64, Ordering::Relaxed}}};
use template::{Context, function, text};
use tokio::sync::oneshot;

const NS: &str = "http://cloudformation.amazonaws.com/doc/2010-05-15/";
const STACK: &str = "cfn-stack";
/// The template of each stack: as it was given, and as it was used.
const TEXT: &str = "cfn-template";
const CHANGE: &str = "cfn-change";
const EVENT: &str = "cfn-event";

pub struct Cfn {
    kv: Arc<Kv>,
    pub own: Arc<Own>,
    pub ecr: Arc<Ecr>,
    pub containers: Arc<Containers>,
    /// This emulator's address, as queue URLs have it.
    pub base: String,
    lock: Mutex<()>,
    waiting: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    /// Stacks that are being worked on, and whether they were asked to stop.
    busy: Mutex<HashMap<String, Arc<AtomicBool>>>,
    count: AtomicU64,
}

/// A template that was checked, with everything known that can be known before it is deployed.
pub struct Plan {
    context: Context,
    /// By logical name: `type`, `props`, `deps`, `policy` and `replace_policy`.
    resources: BTreeMap<String, Value>,
    outputs: Value,
    parameters: Vec<Value>,
    tags: Vec<Value>,
    capabilities: Value,
    description: Value,
    imports: BTreeSet<String>,
    body: String,
    template: Value,
    token: Value,
    on_failure: String,
}

pub fn bad(m: impl Into<String>) -> AwsError {
    AwsError::new(400, "ValidationError", m)
}
fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}
fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
fn yes(v: &Value) -> bool {
    v == "true" || *v == true
}
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
fn need<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().filter(|t| !t.is_empty()).ok_or_else(|| bad(format!("1 validation error detected: Value null at '{}{}' failed to satisfy constraint: Member must not be null", k[..1].to_lowercase(), &k[1..])))
}

impl Cfn {
    pub fn new(kv: Arc<Kv>, own: Arc<Own>, ecr: Arc<Ecr>, containers: Arc<Containers>, base: String) -> Result<Arc<Cfn>> {
        let me = Arc::new(Cfn { kv, own, ecr, containers, base: base.trim_end_matches('/').into(), lock: Mutex::default(), waiting: Mutex::default(), busy: Mutex::default(), count: AtomicU64::default() });
        // Work that a stop of the emulator cut short does not go on by itself.
        for v in me.kv.list(STACK)? {
            let (now, id) = (s(&v, "status"), s(&v, "id"));
            let then = match now {
                "CREATE_IN_PROGRESS" => "CREATE_FAILED", "ROLLBACK_IN_PROGRESS" => "ROLLBACK_FAILED", "DELETE_IN_PROGRESS" => "DELETE_FAILED", "UPDATE_COMPLETE_CLEANUP_IN_PROGRESS" => "UPDATE_COMPLETE",
                n if n.starts_with("UPDATE_") && n.ends_with("_IN_PROGRESS") => "UPDATE_ROLLBACK_FAILED",
                _ => continue,
            };
            me.status(id, then, "The emulator was stopped during this operation");
        }
        Ok(me)
    }

    fn waiting(&self) -> MutexGuard<'_, HashMap<String, oneshot::Sender<Value>>> {
        lock(&self.waiting)
    }

    /// The answer of a custom resource.
    pub async fn answer(&self, token: &str, req: Request<Body>) -> Response<Body> {
        let body = to_bytes(req.into_body(), 1 << 20).await.unwrap_or_default();
        let known = self.waiting().remove(token);
        let status = match (known, serde_json::from_slice::<Value>(&body)) {
            (Some(tell), Ok(v)) => { let _ = tell.send(v); 200 }
            (Some(tell), Err(_)) => { let _ = tell.send(json!({"Status": "FAILED", "Reason": "Response is not valid JSON"})); 400 }
            (None, _) => 403,
        };
        Response::builder().status(status).body(Body::empty()).unwrap()
    }

    // ---- stacks ----

    pub fn stack(&self, id: &str) -> Option<Value> {
        self.kv.get(STACK, id).ok()?
    }

    /// Finds a stack by its ID, or by the name of one that was not deleted.
    fn find(&self, name: &str, scope: &Scope) -> Result<Value> {
        let place = format!("arn:aws:cloudformation:{}:{}:stack/", scope.region, scope.account());
        let found = if name.starts_with("arn:") { self.stack(name) } else { self.kv.under(STACK, &format!("{place}{name}/"))?.into_iter().find(|v| v["status"] != "DELETE_COMPLETE") };
        found.ok_or_else(|| bad(format!("Stack with id {name} does not exist")))
    }

    fn edit(&self, id: &str, f: impl FnOnce(&mut Value)) {
        let _guard = lock(&self.lock);
        if let Ok(Some(mut v)) = self.kv.get(STACK, id) {
            f(&mut v);
            if let Err(e) = self.kv.put(STACK, id, &v) { eprintln!("CloudFormation could not save {id}: {}", e.message); }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn event(&self, id: &str, logical: &str, physical: &str, kind: &str, status: &str, reason: &str, props: &Value) {
        let n = self.count.fetch_add(1, Relaxed);
        let mut e = json!({"StackId": id, "EventId": uuid::Uuid::new_v4().to_string(), "StackName": id.split('/').nth(1), "LogicalResourceId": logical, "PhysicalResourceId": physical, "ResourceType": kind, "Timestamp": iso(now_ms()), "ResourceStatus": status});
        if kind != "AWS::CloudFormation::Stack" || logical != s(&e, "StackName") { e["EventId"] = json!(format!("{logical}-{status}-{}", s(&e, "EventId"))); }
        if !reason.is_empty() { e["ResourceStatusReason"] = json!(reason); }
        if !props.is_null() { e["ResourceProperties"] = json!(props.to_string()); }
        if let Some(v) = self.stack(id) {
            if !v["token"].is_null() { e["ClientRequestToken"] = v["token"].clone(); }
            if !v["operation"].is_null() { e["_operation"] = v["operation"].clone(); }
        }
        let _ = self.kv.put(EVENT, &format!("{id}|{:013}-{n:08}", now_ms()), &e);
    }

    fn status(&self, id: &str, status: &str, reason: &str) {
        self.edit(id, |v| {
            (v["status"], v["reason"]) = (json!(status), if reason.is_empty() { Value::Null } else { json!(reason) });
            if status == "DELETE_COMPLETE" { v["deleted"] = json!(iso(now_ms())); }
        });
        self.event(id, id.split('/').nth(1).unwrap_or(""), id, "AWS::CloudFormation::Stack", status, reason, &Value::Null);
    }

    /// Reads a file from this emulator's own S3.
    pub async fn object(&self, region: &str, account: &str, bucket: &str, key: &str, version: Option<&str>) -> std::result::Result<String, String> {
        let r = self.own.request("s3", region, account, "GET", &object_path(bucket, key, version), &[], "").await?;
        if r.status != 200 { return Err(format!("S3 error: {}", crate::xml::first(&String::from_utf8_lossy(&r.body), "Message").unwrap_or("Access Denied".into()))) }
        String::from_utf8(r.body.to_vec()).map_err(|_| "The file is not text".into())
    }

    // ---- the API ----

    pub async fn handle(self: &Arc<Self>, req: Request<Body>, scope: &Scope, request_id: &str) -> Response<Body> {
        let go = async {
            let (op, input) = query::read(req).await?;
            Ok((self.call(&op, &input, scope).await?, op))
        };
        match go.await {
            Ok((v, op)) => query::reply(&op, NS, request_id, &v),
            Err(e) => { let e: AwsError = e; e.query_response(request_id) }
        }
    }

    async fn call(self: &Arc<Self>, op: &str, input: &Value, scope: &Scope) -> Result<Value> {
        for (k, what) in [("RollbackConfiguration", "RollbackTriggers"), ("ResourceTypes", ""), ("StackPolicyBody", ""), ("StackPolicyURL", ""), ("ResourcesToImport", "")] {
            if (what.is_empty() && !input[k].is_null()) || (!what.is_empty() && list(&input[k][what]).next().is_some()) { return Err(AwsError::not_implemented(format!("The CloudFormation option {k}"))) }
        }
        match op {
            "CreateStack" => {
                let name = new_name(input)?;
                let plan = self.plan(input, scope, None, true).await?;
                let id = {
                    let _guard = lock(&self.lock);
                    if self.find(&name, scope).is_ok() { return err(400, "AlreadyExistsException", format!("Stack [{name}] already exists")) }
                    self.fresh(&name, scope, input)?
                };
                self.deploy(&id, plan, true)?;
                Ok(json!({"StackId": id}))
            }
            "UpdateStack" => {
                let v = self.find(need(input, "StackName")?, scope)?;
                self.updatable(&v)?;
                let plan = self.plan(input, scope, Some(&v), true).await?;
                if self.changes(&plan, &v).map_err(bad)?.is_none() { return Err(bad("No updates are to be performed.")) }
                self.deploy(s(&v, "id"), plan, false)?;
                Ok(json!({"StackId": v["id"]}))
            }
            "DeleteStack" => {
                // Deleting something that is not there is fine.
                let Ok(v) = self.find(need(input, "StackName")?, scope) else { return Ok(json!({})) };
                if v["status"] == "DELETE_COMPLETE" { return Ok(json!({})) }
                if v["protected"] == true { return Err(bad(format!("Stack [{}] cannot be deleted while TerminationProtection is enabled", s(&v, "name")))) }
                let used: Vec<String> = self.importers(&v)?;
                if let Some(u) = used.first() { return Err(bad(format!("Export {} cannot be deleted as it is in use by {}", v["exports"].as_object().and_then(|e| e.keys().next().cloned()).unwrap_or_default(), u))) }
                let keep: Vec<String> = list(&input["RetainResources"]).filter_map(|r| r.as_str().map(String::from)).collect();
                if !keep.is_empty() && v["status"] != "DELETE_FAILED" { return Err(bad("The specified resources to retain must be in a valid state. Only stacks in the DELETE_FAILED state can retain resources")) }
                if !input["ClientRequestToken"].is_null() { self.edit(s(&v, "id"), |v| v["token"] = input["ClientRequestToken"].clone()); }
                self.start_delete(s(&v, "id"), keep, input["DeletionMode"] == "FORCE_DELETE_STACK");
                Ok(json!({}))
            }
            "CancelUpdateStack" => {
                let v = self.find(need(input, "StackName")?, scope)?;
                if v["status"] != "UPDATE_IN_PROGRESS" { return Err(bad(format!("CancelUpdateStack cannot be called from current stack status {}", s(&v, "status")))) }
                if let Some(b) = lock(&self.busy).get(s(&v, "id")) { b.store(true, Relaxed); }
                Ok(json!({}))
            }
            "ContinueUpdateRollback" | "RollbackStack" => {
                let v = self.find(need(input, "StackName")?, scope)?;
                if v["status"] != "UPDATE_ROLLBACK_FAILED" && !(op == "RollbackStack" && v["status"] == "UPDATE_FAILED") { return Err(bad(format!("Stack:{} is in {} state and can not {}.", s(&v, "id"), s(&v, "status"), if op == "RollbackStack" { "be rolled back" } else { "continue update rollback" }))) }
                self.start_rollback(s(&v, "id"), list(&input["ResourcesToSkip"]).filter_map(|r| r.as_str().map(String::from)).collect());
                Ok(if op == "RollbackStack" { json!({"StackId": v["id"]}) } else { json!({}) })
            }
            "DescribeStacks" => {
                let all = match input["StackName"].as_str() {
                    Some(n) => vec![self.find(n, scope)?],
                    None => { let mut a = self.all(scope)?; a.retain(|v| v["status"] != "DELETE_COMPLETE"); a }
                };
                Ok(json!({"Stacks": all.iter().map(|v| self.show(v)).collect::<Vec<_>>()}))
            }
            "ListStacks" => {
                let mut all = self.all(scope)?;
                all.retain(|v| list(&input["StackStatusFilter"]).next().is_none() || list(&input["StackStatusFilter"]).any(|f| *f == v["status"]));
                Ok(json!({"StackSummaries": all.iter().map(|v| json!({"StackId": v["id"], "StackName": v["name"], "TemplateDescription": v["description"], "CreationTime": v["created"], "LastUpdatedTime": v["updated"], "DeletionTime": v["deleted"], "StackStatus": v["status"], "StackStatusReason": v["reason"], "ParentId": v["parent"], "RootId": v["root"], "DriftInformation": {"StackDriftStatus": "NOT_CHECKED"}})).collect::<Vec<_>>()}))
            }
            "DescribeStackEvents" | "DescribeEvents" => {
                let id = match (input["StackName"].as_str(), input["ChangeSetName"].as_str(), input["OperationId"].as_str()) {
                    (_, Some(c), _) => s(&self.change(c, input, scope)?, "StackId").to_string(),
                    (Some(n), ..) => s(&self.find(n, scope)?, "id").to_string(),
                    (_, _, Some(o)) => s(self.all(scope)?.iter().find(|v| v["operation"] == o).ok_or_else(|| bad("Operation not found"))?, "id").to_string(),
                    _ => return Err(bad("StackName must be specified")),
                };
                let mut all = self.kv.under(EVENT, &format!("{id}|"))?;
                all.reverse();
                if op == "DescribeEvents" {
                    if let Some(o) = input["OperationId"].as_str() { all.retain(|e| e["_operation"] == o); }
                    // The events of a change set are the problems found while it was made. There are none, because it is refused at once.
                    if !input["ChangeSetName"].is_null() { all.clear(); }
                    if yes(&input["Filters"]["FailedEvents"]) { all.retain(|e| s(e, "ResourceStatus").ends_with("_FAILED")); }
                }
                let (page, next) = pages(all, input, 100)?;
                let show = page.into_iter().map(|mut e| {
                    let o = e.as_object_mut().unwrap().shift_remove("_operation");
                    if op == "DescribeEvents" { e.as_object_mut().unwrap().shift_remove("StackName"); (e["OperationId"], e["EventType"]) = (o.unwrap_or_default(), json!("STACK_EVENT")); }
                    e
                }).collect::<Vec<_>>();
                Ok(json!({if op == "DescribeEvents" { "OperationEvents" } else { "StackEvents" }: show, "NextToken": next}))
            }
            "DescribeStackResources" | "ListStackResources" | "DescribeStackResource" => {
                let v = match (input["StackName"].as_str(), input["PhysicalResourceId"].as_str()) {
                    (None, Some(p)) => self.all(scope)?.into_iter().find(|v| v["resources"].as_object().is_some_and(|r| r.values().any(|r| r["id"] == p))).ok_or_else(|| bad(format!("Stack for {p} does not exist")))?,
                    _ => self.find(need(input, "StackName")?, scope)?,
                };
                let one = input["LogicalResourceId"].as_str();
                let mut all: Vec<Value> = v["resources"].as_object().into_iter().flatten().filter(|(n, _)| one.is_none_or(|o| o == *n)).map(|(n, r)| {
                    let mut x = json!({"LogicalResourceId": n, "PhysicalResourceId": r["id"], "ResourceType": r["type"], "ResourceStatus": r["status"], "ResourceStatusReason": r["reason"], "DriftInformation": {"StackResourceDriftStatus": "NOT_CHECKED"}});
                    if op != "ListStackResources" { (x["StackName"], x["StackId"]) = (v["name"].clone(), v["id"].clone()); }
                    x[if op == "DescribeStackResources" { "Timestamp" } else { "LastUpdatedTimestamp" }] = r["at"].clone();
                    if op == "DescribeStackResource" { x["Metadata"] = r["metadata"].as_object().map_or(Value::Null, |m| json!(json!(m).to_string())); }
                    x
                }).collect();
                match op {
                    "DescribeStackResource" => { let n = need(input, "LogicalResourceId")?; Ok(json!({"StackResourceDetail": all.pop().ok_or_else(|| bad(format!("Resource {n} does not exist for stack {}", s(&v, "name"))))?})) }
                    "ListStackResources" => { let (page, next) = pages(all, input, 100)?; Ok(json!({"StackResourceSummaries": page, "NextToken": next})) }
                    _ => Ok(json!({"StackResources": all})),
                }
            }
            "GetTemplate" => {
                let (body, used) = match input["ChangeSetName"].as_str() {
                    Some(c) => { let c = self.change(c, input, scope)?; (c["_body"].clone(), c["_used"].clone()) }
                    None => { let v = self.find(need(input, "StackName")?, scope)?; let t = self.kv.get(TEXT, s(&v, "id"))?.unwrap_or_default(); (t["body"].clone(), t["used"].clone()) }
                };
                Ok(json!({"TemplateBody": if input["TemplateStage"] == "Processed" { json!(used.to_string()) } else { body }, "StagesAvailable": ["Original", "Processed"]}))
            }
            "GetTemplateSummary" | "ValidateTemplate" => {
                let (_, raw) = match input["StackName"].as_str() {
                    Some(n) => { let v = self.find(n, scope)?; let t = self.kv.get(TEXT, s(&v, "id"))?.unwrap_or_default(); (String::new(), template::read(s(&t, "body")).map_err(bad)?) }
                    None => self.source(input, scope, None).await?,
                };
                let t = transform(raw.clone(), scope)?;
                let types = check(&t)?;
                let (needs, why) = capabilities(&t);
                let ps: Vec<Value> = raw["Parameters"].as_object().into_iter().flatten().map(|(n, p)| {
                    let mut x = json!({"ParameterKey": n, "DefaultValue": text(&p["Default"]), "NoEcho": yes(&p["NoEcho"]), "Description": p["Description"]});
                    if op == "GetTemplateSummary" { (x["ParameterType"], x["ParameterConstraints"]) = (json!(p["Type"].as_str().unwrap_or("String")), if p["AllowedValues"].is_null() { json!({}) } else { json!({"AllowedValues": resources::words(&p["AllowedValues"])}) }); }
                    x
                }).collect();
                let mut out = json!({"Parameters": ps, "Description": raw["Description"], "DeclaredTransforms": transforms(&raw)});
                if !needs.is_empty() { (out["Capabilities"], out["CapabilitiesReason"]) = (json!(needs), json!(why)); }
                if op == "GetTemplateSummary" { (out["ResourceTypes"], out["Version"], out["Metadata"]) = (json!(types), json!(raw["AWSTemplateFormatVersion"].as_str().unwrap_or("2010-09-09")), if raw["Metadata"].is_null() { Value::Null } else { json!(raw["Metadata"].to_string()) }); }
                Ok(out)
            }
            "CreateChangeSet" => self.new_change(input, scope).await,
            "DescribeChangeSet" => { let mut c = self.change(need(input, "ChangeSetName")?, input, scope)?; c.as_object_mut().unwrap().retain(|k, _| !k.starts_with('_')); Ok(c) }
            "ListChangeSets" => {
                let v = self.find(need(input, "StackName")?, scope)?;
                Ok(json!({"Summaries": self.kv.list(CHANGE)?.iter().filter(|c| c["StackId"] == v["id"]).map(|c| json!({"StackId": c["StackId"], "StackName": c["StackName"], "ChangeSetId": c["ChangeSetId"], "ChangeSetName": c["ChangeSetName"], "ExecutionStatus": c["ExecutionStatus"], "Status": c["Status"], "StatusReason": c["StatusReason"], "CreationTime": c["CreationTime"], "Description": c["Description"]})).collect::<Vec<_>>()}))
            }
            "DeleteChangeSet" => { let c = self.change(need(input, "ChangeSetName")?, input, scope); if let Ok(c) = c { self.kv.delete(CHANGE, s(&c, "ChangeSetId"))?; } else if !input["StackName"].is_null() { self.find(s(input, "StackName"), scope)?; } Ok(json!({})) }
            "ExecuteChangeSet" => {
                let mut c = self.change(need(input, "ChangeSetName")?, input, scope)?;
                if c["ExecutionStatus"] != "AVAILABLE" { return err(400, "InvalidChangeSetStatus", format!("ChangeSet [{}] cannot be executed in its current status of [{}]", s(&c, "ChangeSetId"), s(&c, "Status"))) }
                let id = s(&c, "StackId").to_string();
                let v = self.stack(&id).ok_or_else(|| bad("The stack is gone"))?;
                let new = v["status"] == "REVIEW_IN_PROGRESS";
                if !new { self.updatable(&v)?; }
                let mut ask = c["_input"].clone();
                for k in ["ClientRequestToken", "DisableRollback"] { if !input[k].is_null() { ask[k] = input[k].clone(); } }
                let plan = self.plan(&ask, scope, (!new).then_some(&v), false).await?;
                if new { self.edit(&id, |v| for (k, n) in [("DisableRollback", "disable_rollback"), ("NotificationARNs", "notify"), ("RoleARN", "role")] { if !ask[k].is_null() { v[n] = ask[k].clone(); } }); }
                self.deploy(&id, plan, new)?;
                // The others were made for the stack as it was before.
                for o in self.kv.list(CHANGE)? { if o["StackId"] == c["StackId"] && o["ChangeSetId"] != c["ChangeSetId"] { self.kv.delete(CHANGE, s(&o, "ChangeSetId"))?; } }
                c["ExecutionStatus"] = json!("EXECUTE_COMPLETE");
                self.kv.put(CHANGE, s(&c, "ChangeSetId"), &c)?;
                self.edit(&id, |v| v["change"] = c["ChangeSetId"].clone());
                Ok(json!({}))
            }
            "ListExports" => Ok(json!({"Exports": self.all(scope)?.iter().flat_map(|v| v["exports"].as_object().into_iter().flatten().map(|(n, x)| json!({"ExportingStackId": v["id"], "Name": n, "Value": x})).collect::<Vec<_>>()).collect::<Vec<_>>()})),
            "ListImports" => {
                let n = need(input, "ExportName")?;
                let used: Vec<Value> = self.all(scope)?.iter().filter(|v| v["status"] != "DELETE_COMPLETE" && list(&v["imports"]).any(|i| i == n)).map(|v| v["name"].clone()).collect();
                if used.is_empty() { return Err(bad(format!("Export '{n}' is not imported by any stack."))) }
                Ok(json!({"Imports": used}))
            }
            "UpdateTerminationProtection" => {
                let v = self.find(need(input, "StackName")?, scope)?;
                if v["status"] == "DELETE_COMPLETE" { return Err(bad(format!("Stack [{}] does not exist", s(&v, "name")))) }
                self.edit(s(&v, "id"), |v| v["protected"] = json!(yes(&input["EnableTerminationProtection"])));
                Ok(json!({"StackId": v["id"]}))
            }
            _ => Err(AwsError::not_implemented(format!("cloudformation:{op}"))),
        }
    }

    fn all(&self, scope: &Scope) -> Result<Vec<Value>> {
        let mut all = self.kv.under(STACK, &format!("arn:aws:cloudformation:{}:{}:stack/", scope.region, scope.account()))?;
        all.sort_by(|a, b| s(b, "created").cmp(s(a, "created")));
        Ok(all)
    }

    fn show(&self, v: &Value) -> Value {
        let (mut ps, hidden) = (v["parameters"].clone(), &v["hidden"]);
        for p in ps.as_array_mut().into_iter().flatten() { if list(hidden).any(|h| *h == p["ParameterKey"]) { p["ParameterValue"] = json!("****"); } }
        json!({"StackId": v["id"], "StackName": v["name"], "ChangeSetId": v["change"], "Description": v["description"], "Parameters": ps, "CreationTime": v["created"], "LastUpdatedTime": v["updated"], "DeletionTime": v["deleted"], "RollbackConfiguration": {},
            "StackStatus": v["status"], "StackStatusReason": v["reason"], "DisableRollback": yes(&v["disable_rollback"]), "NotificationARNs": v["notify"].as_array().cloned().unwrap_or_default(), "TimeoutInMinutes": v["timeout"], "Capabilities": v["capabilities"], "Outputs": v["outputs"], "RoleARN": v["role"],
            "Tags": v["tags"].as_array().cloned().unwrap_or_default(), "EnableTerminationProtection": v["protected"] == true, "ParentId": v["parent"], "RootId": v["root"], "DriftInformation": {"StackDriftStatus": "NOT_CHECKED"}, "LastOperations": if v["operation"].is_null() { json!([]) } else { json!([{"OperationType": v["operation_type"], "OperationId": v["operation"]}]) }})
    }

    fn updatable(&self, v: &Value) -> Result<()> {
        match s(v, "status") {
            "CREATE_COMPLETE" | "UPDATE_COMPLETE" | "UPDATE_ROLLBACK_COMPLETE" => Ok(()),
            // A stack that failed and kept what it had can be repaired with a new template.
            "CREATE_FAILED" | "UPDATE_FAILED" if yes(&v["disable_rollback"]) => Ok(()),
            now => Err(bad(format!("Stack:{} is in {now} state and can not be updated.", s(v, "id")))),
        }
    }

    /// Writes a stack that has nothing in it yet.
    fn fresh(&self, name: &str, scope: &Scope, input: &Value) -> Result<String> {
        let id = format!("arn:aws:cloudformation:{}:{}:stack/{name}/{}", scope.region, scope.account(), uuid::Uuid::new_v4());
        let parent = input["_parent"].as_str().and_then(|p| self.stack(p));
        let v = json!({"id": id, "name": name, "region": scope.region, "account": scope.account(), "status": "REVIEW_IN_PROGRESS", "created": iso(now_ms()), "resources": {}, "outputs": [], "exports": {}, "imports": [], "parameters": [], "tags": [],
            "protected": yes(&input["EnableTerminationProtection"]), "disable_rollback": input["DisableRollback"], "notify": input["NotificationARNs"], "timeout": input["TimeoutInMinutes"], "role": input["RoleARN"], "parent": parent.as_ref().map(|p| p["id"].clone()), "root": parent.map(|p| if p["root"].is_null() { p["id"].clone() } else { p["root"].clone() })});
        self.kv.put(STACK, &id, &v)?;
        Ok(id)
    }

    /// Stacks that use a value this one exports.
    fn importers(&self, v: &Value) -> Result<Vec<String>> {
        let place = s(v, "id").split(":stack/").next().unwrap_or("").to_string();
        Ok(self.kv.under(STACK, &place)?.iter().filter(|o| o["status"] != "DELETE_COMPLETE" && o["id"] != v["id"] && list(&o["imports"]).any(|i| !v["exports"][i.as_str().unwrap_or("")].is_null())).map(|o| s(o, "name").to_string()).collect())
    }

    // ---- change sets ----

    fn change(&self, name: &str, input: &Value, scope: &Scope) -> Result<Value> {
        let missing = || AwsError::new(404, "ChangeSetNotFound", format!("ChangeSet [{name}] does not exist"));
        if name.starts_with("arn:") { return self.kv.get(CHANGE, name)?.ok_or_else(missing) }
        let v = self.find(need(input, "StackName")?, scope)?;
        self.kv.list(CHANGE)?.into_iter().find(|c| c["ChangeSetName"] == name && c["StackId"] == v["id"]).ok_or_else(missing)
    }

    async fn new_change(&self, input: &Value, scope: &Scope) -> Result<Value> {
        let (name, stack) = (need(input, "ChangeSetName")?, need(input, "StackName")?);
        let kind = input["ChangeSetType"].as_str().unwrap_or("UPDATE");
        if kind == "IMPORT" { return Err(AwsError::not_implemented("Importing resources into a stack")) }
        let old = self.find(stack, scope).ok();
        let old = match (kind, old) {
            ("CREATE", Some(v)) if v["status"] == "REVIEW_IN_PROGRESS" => Some(v),
            ("CREATE", Some(v)) => return Err(bad(format!("Stack [{}] already exists and cannot be created again with the changeSet [{name}].", s(&v, "name")))),
            ("CREATE", None) => None,
            (_, None) => return Err(bad(format!("Stack [{stack}] does not exist"))),
            (_, Some(v)) => { self.updatable(&v)?; Some(v) }
        };
        if old.is_some() && self.change(name, input, scope).is_ok() { return err(400, "AlreadyExistsException", format!("ChangeSet {name} cannot be created due to a mismatch with existing attribute Name")) }
        let live = old.as_ref().filter(|v| v["status"] != "REVIEW_IN_PROGRESS");
        let plan = self.plan(input, scope, live, false).await?;
        let nothing = json!({"resources": {}, "outputs": [], "tags": []});
        let changes = self.changes(&plan, live.unwrap_or(&nothing)).map_err(bad)?;
        let id = match &old { Some(v) => s(v, "id").to_string(), None => { let _guard = lock(&self.lock); self.fresh(&new_name(input)?, scope, input)? } };
        if old.is_none() { self.event(&id, stack, &id, "AWS::CloudFormation::Stack", "REVIEW_IN_PROGRESS", "User Initiated", &Value::Null); }
        let change = format!("arn:aws:cloudformation:{}:{}:changeSet/{name}/{}", scope.region, scope.account(), uuid::Uuid::new_v4());
        // Everything is written down, so that running it later does the same thing.
        let mut ask = input.clone();
        let o = ask.as_object_mut().unwrap();
        for k in ["TemplateURL", "UsePreviousTemplate", "Action", "Version"] { o.shift_remove(k); }
        ask["TemplateBody"] = json!(plan.body);
        ask["Parameters"] = plan.parameters.iter().map(|p| json!({"ParameterKey": p["ParameterKey"], "ParameterValue": p["ParameterValue"]})).collect();
        ask["OnFailure"] = input["OnStackFailure"].clone();
        let made = changes.is_some();
        let c = json!({"ChangeSetName": name, "ChangeSetId": change, "StackId": id, "StackName": id.split('/').nth(1), "Description": input["Description"], "Parameters": plan.parameters, "CreationTime": iso(now_ms()), "ExecutionStatus": if made { "AVAILABLE" } else { "UNAVAILABLE" },
            "Status": if made { "CREATE_COMPLETE" } else { "FAILED" }, "StatusReason": if made { Value::Null } else { json!("The submitted information didn't contain changes. Submit different information to create a change set.") }, "NotificationARNs": input["NotificationARNs"].as_array().cloned().unwrap_or_default(), "RollbackConfiguration": {},
            "Capabilities": plan.capabilities, "Tags": plan.tags, "Changes": changes.unwrap_or_default(), "IncludeNestedStacks": yes(&input["IncludeNestedStacks"]), "OnStackFailure": input["OnStackFailure"], "_input": ask, "_body": plan.body, "_used": plan.template});
        self.kv.put(CHANGE, &change, &c)?;
        Ok(json!({"Id": change, "StackId": id}))
    }

    /// What would change, or nothing if everything is as it should be. This does not call any service.
    fn changes(&self, plan: &Plan, v: &Value) -> std::result::Result<Option<Vec<Value>>, String> {
        let old = v["resources"].as_object().cloned().unwrap_or_default();
        let mut c = plan.context.clone();
        c.loose = true;
        c.resources = old.clone();
        let (mut out, mut same) = (vec![], true);
        for n in order(&plan.resources)? {
            let r = &plan.resources[&n];
            let props = plan.props(&c, &n)?;
            let mut x = json!({"Action": "Add", "LogicalResourceId": n, "PhysicalResourceId": Value::Null, "ResourceType": r["type"], "Scope": [], "Details": []});
            if let Some(was) = old.get(&n) {
                let kind = catalog::find(s(r, "type"));
                let diff = engine::differs(&was["props"], &props);
                if was["type"] == r["type"] && diff.is_empty() {
                    same &= was["policy"] == r["policy"] && was["metadata"] == r["metadata"];
                    continue;
                }
                let new = was["type"] != r["type"] || diff.iter().any(|p| kind.is_some_and(|k| k.needs_new(p)));
                (x["Action"], x["PhysicalResourceId"], x["Replacement"]) = (json!("Modify"), was["id"].clone(), json!(if new { "True" } else { "False" }));
                x["Scope"] = json!(if diff.iter().any(|d| d == "Tags") { if diff.len() > 1 { vec!["Properties", "Tags"] } else { vec!["Tags"] } } else { vec!["Properties"] });
                x["Details"] = diff.iter().map(|p| json!({"Target": {"Attribute": if p == "Tags" { "Tags" } else { "Properties" }, "Name": p, "RequiresRecreation": if kind.is_some_and(|k| k.needs_new(p)) { "Always" } else { "Never" }}, "Evaluation": "Static", "ChangeSource": "DirectModification"})).collect();
                if new { c.resources.remove(&n); }
            }
            out.push(json!({"Type": "Resource", "ResourceChange": x}));
        }
        for (n, r) in &old {
            if !plan.resources.contains_key(n) { out.push(json!({"Type": "Resource", "ResourceChange": {"Action": "Remove", "LogicalResourceId": n, "PhysicalResourceId": r["id"], "ResourceType": r["type"], "Scope": [], "Details": [], "PolicyAction": if r["policy"] == "Retain" { "Retain" } else { "Delete" }}})); }
        }
        let outputs = plan.outputs(&c)?.0;
        same &= json!(outputs) == v["outputs"] && json!(plan.tags) == v["tags"];
        Ok((!out.is_empty() || !same).then_some(out))
    }

    // ---- preparing ----

    /// The template of a request: its text, and what it means.
    async fn source(&self, input: &Value, scope: &Scope, old: Option<&Value>) -> Result<(String, Value)> {
        let body = if let Some(b) = input["TemplateBody"].as_str() {
            b.to_string()
        } else if let Some(u) = input["TemplateURL"].as_str() {
            let (b, k, v) = s3_place(u).ok_or_else(|| bad(format!("TemplateURL must be a supported URL. This emulator only reads templates from its own S3: {u}")))?;
            self.object(&scope.region, scope.account(), &b, &k, v.as_deref()).await.map_err(bad)?
        } else if let (true, Some(v)) = (yes(&input["UsePreviousTemplate"]), old) {
            s(&self.kv.get(TEXT, s(v, "id"))?.unwrap_or_default(), "body").to_string()
        } else {
            return Err(bad("Either Template URL or Template Body must be specified."));
        };
        let t = template::read(&body).map_err(bad)?;
        Ok((body, t))
    }

    async fn plan(&self, input: &Value, scope: &Scope, old: Option<&Value>, strict: bool) -> Result<Plan> {
        let (body, raw) = self.source(input, scope, old).await?;
        let macros = !transforms(&raw).is_empty();
        let t = transform(raw, scope)?;
        check(&t)?;
        let given: Vec<&str> = list(&input["Capabilities"]).filter_map(Value::as_str).collect();
        let (mut needs, _) = capabilities(&t);
        if given.contains(&"CAPABILITY_NAMED_IAM") || (needs == ["CAPABILITY_IAM"] && given.contains(&"CAPABILITY_IAM")) { needs.clear(); }
        // A change set shows what a macro did before anything happens, so there it needs no permission.
        if strict && macros && !given.contains(&"CAPABILITY_AUTO_EXPAND") { needs.push("CAPABILITY_AUTO_EXPAND"); }
        if !needs.is_empty() { return err(400, "InsufficientCapabilitiesException", format!("Requires capabilities : [{}]", needs.join(", "))) }

        // Parameters.
        let about = t["Parameters"].as_object().cloned().unwrap_or_default();
        let before = |k: &str| old.and_then(|v| list(&v["parameters"]).find(|p| p["ParameterKey"] == k).and_then(|p| text(&p["ParameterValue"])));
        let mut values: BTreeMap<String, String> = BTreeMap::new();
        for p in list(&input["Parameters"]) {
            let k = s(p, "ParameterKey");
            let v = if yes(&p["UsePreviousValue"]) { before(k).ok_or_else(|| bad(format!("Invalid input for parameter key {k}. Cannot specify usePreviousValue as true for a parameter key not in the previous template")))? } else { s(p, "ParameterValue").to_string() };
            values.insert(k.into(), v);
        }
        let extra: Vec<&String> = values.keys().filter(|k| !about.contains_key(*k)).collect();
        if !extra.is_empty() { return Err(bad(format!("Parameters: [{}] do not exist in the template", extra.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(", ")))) }
        for (k, a) in &about { if !values.contains_key(k) && let Some(d) = text(&a["Default"]) { values.insert(k.clone(), d); } }
        let lost: Vec<&str> = about.keys().filter(|k| !values.contains_key(*k)).map(String::as_str).collect();
        if !lost.is_empty() { return Err(bad(format!("Parameters: [{}] must have values", lost.join(", ")))) }

        let mut c = Context { mappings: t["Mappings"].clone(), port: self.containers.public_port(), ..Default::default() };
        let mut parameters = vec![];
        for (k, a) in &about {
            let mut value = values[k].clone();
            let mut p = json!({"ParameterKey": k, "ParameterValue": value});
            if a["Type"].as_str().is_some_and(|t| t.starts_with("AWS::SSM::Parameter::Value<")) {
                value = self.own.json("ssm", "GetParameter", &scope.region, scope.account(), &json!({"Name": value, "WithDecryption": true})).await.ok().and_then(|v| v["Parameter"]["Value"].as_str().map(String::from)).ok_or_else(|| bad(format!("Unable to fetch parameters [{value}] from parameter store for this account.")))?;
                p["ResolvedValue"] = json!(value);
            }
            c.names.insert(k.clone(), template::parameter(k, a, &value).map_err(bad)?);
            parameters.push(p);
        }
        let name = old.map_or(s(input, "StackName"), |v| s(v, "name"));
        for (k, v) in [("AWS::Region", scope.region.as_str()), ("AWS::AccountId", scope.account()), ("AWS::Partition", "aws"), ("AWS::URLSuffix", "amazonaws.com"), ("AWS::StackName", name.strip_prefix("arn:").map_or(name, |n| n.split('/').nth(1).unwrap_or(n)))] { c.names.insert(k.into(), json!(v)); }
        c.names.insert("AWS::NotificationARNs".into(), json!(input["NotificationARNs"].as_array().cloned().unwrap_or_default()));
        // The ID is known once the stack exists.
        c.names.insert("AWS::StackId".into(), old.map_or(json!("<the stack's ID>"), |v| v["id"].clone()));
        for v in self.all(scope)? { if v["status"] != "DELETE_COMPLETE" { c.exports.extend(v["exports"].as_object().cloned().unwrap_or_default()); } }
        for (n, r) in t["Rules"].as_object().into_iter().flatten() {
            if !r["RuleCondition"].is_null() && !c.condition(&r["RuleCondition"]).map_err(bad)? { continue }
            for a in list(&r["Assertions"]) { if !c.condition(&a["Assert"]).map_err(bad)? { return Err(bad(format!("Template error: Rule {n} failed: {}", a["AssertDescription"].as_str().unwrap_or("the assertion is not true")))) } }
        }
        c.set_conditions(&t["Conditions"]).map_err(bad)?;

        // What is left once conditions have had their say.
        let on = |v: &Value| -> Result<bool> { v["Condition"].as_str().map_or(Ok(true), |n| c.conditions.get(n).and_then(Value::as_bool).ok_or_else(|| bad(format!("Template format error: Unresolved condition dependency {n} in the Resources block of the template")))) };
        let all = t["Resources"].as_object().unwrap();
        let mut resources = BTreeMap::new();
        let (mut unknown, mut imports) = (BTreeSet::new(), BTreeSet::new());
        for (n, r) in all {
            if !on(r)? { continue }
            for k in ["CreationPolicy"] { if !r[k].is_null() { return Err(AwsError::not_implemented(format!("The attribute {k} ({n})"))) } }
            let props = c.choose(&r["Properties"]).map_err(bad)?;
            let mut deps = BTreeSet::new();
            template::names(&props, &mut deps);
            for d in &deps { if !all.contains_key(d) && !c.names.contains_key(d) && d != "AWS::NoValue" { unknown.insert(d.clone()); } }
            for d in list(&r["DependsOn"]).chain(r["DependsOn"].is_string().then_some(&r["DependsOn"])).filter_map(Value::as_str) { if !all.contains_key(d) { unknown.insert(d.into()); } deps.insert(d.into()); }
            find_imports(&props, &c, &mut imports)?;
            resources.insert(n.clone(), json!({"type": r["Type"], "props": props, "deps": deps, "policy": r["DeletionPolicy"], "replace_policy": r["UpdateReplacePolicy"], "metadata": r["Metadata"]}));
        }
        if !unknown.is_empty() { return Err(bad(format!("Template format error: Unresolved resource dependencies [{}] in the Resources block of the template", unknown.into_iter().collect::<Vec<_>>().join(", ")))) }
        let live: BTreeSet<String> = resources.keys().cloned().collect();
        for r in resources.values_mut() { r["deps"].as_array_mut().unwrap().retain(|d| live.contains(d.as_str().unwrap_or(""))); }
        order(&resources).map_err(bad)?;
        let mut outputs = json!({});
        for (n, o) in t["Outputs"].as_object().into_iter().flatten() {
            if !on(o)? { continue }
            let o = c.choose(o).map_err(bad)?;
            let mut used = BTreeSet::new();
            template::names(&o, &mut used);
            if let Some(d) = used.iter().find(|d| !live.contains(*d) && !c.names.contains_key(*d) && *d != "AWS::NoValue") { return Err(bad(format!("Unresolved resource dependencies [{d}] in the Outputs block of the template"))) }
            find_imports(&o, &c, &mut imports)?;
            outputs[n] = o;
        }
        let tags = if input["Tags"].is_null() { old.map_or(vec![], |v| list(&v["tags"]).cloned().collect()) } else { list(&input["Tags"]).cloned().collect() };
        let on_failure = if yes(&input["DisableRollback"]) { "DO_NOTHING" } else { input["OnFailure"].as_str().unwrap_or("ROLLBACK") };
        let plan = Plan { context: c, resources, outputs, parameters, tags, capabilities: json!(given), description: t["Description"].clone(), imports, body, template: t, token: input["ClientRequestToken"].clone(), on_failure: on_failure.into() };

        // Refuse what cannot be done now, instead of halfway.
        let mut c = plan.context.clone();
        c.loose = true;
        for (n, r) in &plan.resources {
            let props = plan.props(&c, n).map_err(bad)?;
            let Some(k) = catalog::find(s(r, "type")) else { continue };
            if let Some(p) = props.as_object().into_iter().flatten().map(|p| p.0).find(|p| k.unknown(p)) { return Err(AwsError::not_implemented(format!("The property {p} of {} ({n})", s(r, "type")))) }
        }
        Ok(plan)
    }
}

impl Plan {
    /// A resource's properties, with the stack's tags among its own.
    fn props(&self, c: &Context, name: &str) -> std::result::Result<Value, String> {
        let r = &self.resources[name];
        let mut p = c.resolve(&r["props"])?.unwrap_or_default();
        if !p.is_object() { p = json!({}); }
        if !self.tags.is_empty() && catalog::find(s(r, "type")).is_some_and(|k| k.takes_tags()) {
            if p["Tags"].is_null() { p["Tags"] = json!([]); }
            let has = |p: &Value, k: &str| p["Tags"].as_object().is_some_and(|o| o.contains_key(k)) || list(&p["Tags"]).any(|t| t["Key"] == k);
            for t in &self.tags {
                if has(&p, s(t, "Key")) { continue }
                match &mut p["Tags"] { Value::Object(o) => { o.insert(s(t, "Key").into(), t["Value"].clone()); } Value::Array(a) => a.push(t.clone()), _ => {} }
            }
            // Some types write tags as a map.
            if s(r, "type").starts_with("AWS::ApiGatewayV2::") || s(r, "type") == "AWS::SSM::Parameter" || s(r, "type") == "AWS::Lambda::EventSourceMapping" { if let Some(a) = p["Tags"].as_array() { p["Tags"] = a.iter().map(|t| (s(t, "Key").to_string(), t["Value"].clone())).collect::<Map<_, _>>().into(); } }
        }
        Ok(p)
    }

    /// The outputs, and those that other stacks can use.
    fn outputs(&self, c: &Context) -> std::result::Result<(Vec<Value>, Map<String, Value>), String> {
        let (mut out, mut exports) = (vec![], Map::new());
        for (n, o) in self.outputs.as_object().into_iter().flatten() {
            let v = c.resolve(&o["Value"])?.unwrap_or_default();
            let v = text(&v).ok_or_else(|| format!("Template format error: Output {n} is malformed. The Value field of every Outputs member must evaluate to a String."))?;
            let mut x = json!({"OutputKey": n, "OutputValue": v});
            if let Some(d) = o["Description"].as_str() { x["Description"] = json!(d); }
            if let Some(e) = c.resolve(&o["Export"]["Name"])?.as_ref().and_then(text) { x["ExportName"] = json!(e); exports.insert(e, json!(v)); }
            out.push(x);
        }
        Ok((out, exports))
    }
}

/// Resources with the ones they need first.
fn order(all: &BTreeMap<String, Value>) -> std::result::Result<Vec<String>, String> {
    let (mut out, mut left): (Vec<String>, BTreeSet<&String>) = (vec![], all.keys().collect());
    while !left.is_empty() {
        let next: Vec<&String> = left.iter().filter(|n| !list(&all[**n]["deps"]).any(|d| left.iter().any(|l| *d == l.as_str()))).copied().collect();
        if next.is_empty() { return Err(format!("Circular dependency between resources: [{}]", left.into_iter().cloned().collect::<Vec<_>>().join(", "))) }
        for n in next { left.remove(n); out.push(n.clone()); }
    }
    Ok(out)
}

fn find_imports(v: &Value, c: &Context, out: &mut BTreeSet<String>) -> Result<()> {
    if let Some(("Fn::ImportValue", a)) = function(v) {
        let mut c = c.clone();
        c.loose = true;
        if let Some(n) = c.resolve(a).map_err(bad)?.as_ref().and_then(text) { out.insert(n); }
        return Ok(());
    }
    match v { Value::Object(o) => o.values().try_for_each(|v| find_imports(v, c, out)), Value::Array(a) => a.iter().try_for_each(|v| find_imports(v, c, out)), _ => Ok(()) }
}

fn transforms(t: &Value) -> Vec<String> {
    match &t["Transform"] { Value::String(s) => vec![s.clone()], v => list(v).filter_map(|x| x.as_str().or(x["Name"].as_str()).map(String::from)).collect() }
}

fn transform(mut t: Value, scope: &Scope) -> Result<Value> {
    for n in transforms(&t) {
        match n.as_str() {
            "AWS::Serverless-2016-10-31" => t = sam::expand(t, &scope.region).map_err(|e| bad(format!("Transform AWS::Serverless-2016-10-31 failed with: Invalid Serverless Application Specification document. {e}")))?,
            // Its functions are always understood here.
            "AWS::LanguageExtensions" => {}
            n => return Err(AwsError::not_implemented(format!("The transform {n}"))),
        }
    }
    Ok(t)
}

/// Checks the outline of a template, and returns the types it uses.
fn check(t: &Value) -> Result<Vec<String>> {
    for k in t.as_object().unwrap().keys() {
        if !["AWSTemplateFormatVersion", "Description", "Metadata", "Parameters", "Rules", "Mappings", "Conditions", "Transform", "Resources", "Outputs", "Globals"].contains(&k.as_str()) { return Err(bad(format!("Invalid template property or properties [{k}]"))) }
    }
    let Some(all) = t["Resources"].as_object().filter(|r| !r.is_empty()) else { return Err(bad("Template format error: At least one Resources member must be defined.")) };
    let (mut types, mut strange) = (BTreeSet::new(), BTreeSet::new());
    for (n, r) in all {
        if n.starts_with("Fn::ForEach") { return Err(AwsError::not_implemented("Fn::ForEach")) }
        if n.is_empty() || !n.bytes().all(|b| b.is_ascii_alphanumeric()) { return Err(bad(format!("Template format error: Resource name {n} is non alphanumeric."))) }
        let k = r["Type"].as_str().ok_or_else(|| bad(format!("Template format error: [/Resources/{n}] Every Resources object must contain a Type member.")))?;
        if let Some(x) = r.as_object().unwrap().keys().find(|x| !["Type", "Properties", "DependsOn", "Condition", "Metadata", "DeletionPolicy", "UpdateReplacePolicy", "CreationPolicy", "UpdatePolicy"].contains(&x.as_str())) { return Err(bad(format!("Invalid template resource property '{x}'"))) }
        types.insert(k.to_string());
        if !catalog::exists(k) { strange.insert(k.to_string()); }
    }
    if !strange.is_empty() { return Err(AwsError::not_implemented(format!("The resource type {}", strange.into_iter().collect::<Vec<_>>().join(", ")))) }
    Ok(types.into_iter().collect())
}

/// What a person must agree to before this template may run.
fn capabilities(t: &Value) -> (Vec<&'static str>, String) {
    let (mut named, mut found) = (false, BTreeSet::new());
    for r in t["Resources"].as_object().into_iter().flatten().map(|r| r.1) {
        let k = s(r, "Type");
        if ["Role", "User", "Group", "Policy", "ManagedPolicy", "InstanceProfile", "AccessKey", "UserToGroupAddition", "RolePolicy"].iter().any(|n| k.strip_prefix("AWS::IAM::") == Some(n)) {
            found.insert(k.to_string());
            named |= ["RoleName", "UserName", "GroupName", "ManagedPolicyName", "InstanceProfileName"].iter().any(|n| k[10..].starts_with(&n[..n.len() - 4]) && !r["Properties"][*n].is_null());
        }
    }
    let why = format!("The following resource(s) require capabilities: [{}]", found.iter().cloned().collect::<Vec<_>>().join(", "));
    (if found.is_empty() { vec![] } else if named { vec!["CAPABILITY_NAMED_IAM"] } else { vec!["CAPABILITY_IAM"] }, why)
}

fn new_name(input: &Value) -> Result<String> {
    let n = need(input, "StackName")?;
    if n.len() > 128 || !n.starts_with(|c: char| c.is_ascii_alphabetic()) || !n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err(bad(format!("1 validation error detected: Value '{n}' at 'stackName' failed to satisfy constraint: Member must satisfy regular expression pattern: [a-zA-Z][-a-zA-Z0-9]*")));
    }
    Ok(n.into())
}

fn pages(mut all: Vec<Value>, input: &Value, size: usize) -> Result<(Vec<Value>, Value)> {
    let from: usize = match input["NextToken"].as_str() { None => 0, Some(t) => t.parse().map_err(|_| bad("NextToken is not valid"))? };
    let mut rest = all.split_off(from.min(all.len()));
    let next = if rest.len() > size { rest.truncate(size); json!((from + size).to_string()) } else { Value::Null };
    Ok((rest, next))
}
