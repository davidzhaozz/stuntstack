//! Brings a stack to the state its template describes, and back again if that fails.
use super::*;
use resources::{Do, Made, Old};
use std::time::Duration;
use tokio::task::JoinSet;

/// How many resources of one stack are worked on at the same time.
const AT_ONCE: usize = 12;

/// The properties that are not the same.
pub fn differs(a: &Value, b: &Value) -> Vec<String> {
    let keys: BTreeSet<&String> = [a, b].into_iter().filter_map(Value::as_object).flat_map(Map::keys).collect();
    keys.into_iter().filter(|k| resources::words(&a[k.as_str()]) != resources::words(&b[k.as_str()])).cloned().collect()
}

struct Failure {
    names: Vec<String>,
    stopped: bool,
}

/// Something that is no longer needed, to be deleted when everything else is done.
type Gone = (String, Value);

impl Cfn {
    fn begin(&self, id: &str) -> Arc<AtomicBool> {
        let stop = Arc::new(AtomicBool::new(false));
        lock(&self.busy).insert(id.into(), stop.clone());
        stop
    }
    fn end(&self, id: &str, stop: &Arc<AtomicBool>) {
        lock(&self.busy).retain(|k, v| k != id || !Arc::ptr_eq(v, stop));
    }

    /// Starts to create or update a stack, and returns at once.
    pub(super) fn deploy(self: &Arc<Self>, id: &str, mut plan: Plan, new: bool) -> Result<()> {
        plan.context.names.insert("AWS::StackId".into(), json!(id));
        {
            let mut busy = lock(&self.busy);
            if busy.contains_key(id) { return Err(bad(format!("Stack:{id} is being changed already and can not be updated."))) }
            busy.insert(id.into(), Arc::default());
        }
        let stop = lock(&self.busy)[id].clone();
        self.edit(id, |v| {
            (v["token"], v["operation"], v["operation_type"]) = (plan.token.clone(), json!(uuid::Uuid::new_v4().to_string()), json!(if new { "CREATE_STACK" } else { "UPDATE_STACK" }));
            if new { (v["parameters"], v["tags"], v["capabilities"], v["description"], v["hidden"], v["imports"]) = (json!(plan.parameters), json!(plan.tags), plan.capabilities.clone(), plan.description.clone(), plan.hidden(), json!(plan.imports)); }
            else { v["updated"] = json!(iso(now_ms())); v["undo"] = v["resources"].clone(); }
        });
        if new { self.kv.put(TEXT, id, &json!({"body": plan.body, "used": plan.template}))?; }
        self.status(id, if new { "CREATE_IN_PROGRESS" } else { "UPDATE_IN_PROGRESS" }, "User Initiated");
        let (me, id) = (self.clone(), id.to_string());
        tokio::spawn(async move {
            me.run(&id, plan, new, &stop).await;
            me.end(&id, &stop);
        });
        Ok(())
    }

    async fn run(self: &Arc<Self>, id: &str, plan: Plan, new: bool, stop: &Arc<AtomicBool>) {
        let (word, plan) = (if new { "create" } else { "update" }, Arc::new(plan));
        let (gone, failure) = self.apply(id, &plan, stop).await;
        let result = match failure {
            None => self.finish(id, &plan, new),
            Some(f) if f.stopped => Err(if new { "Resource creation cancelled".into() } else { "Update cancelled by user.".into() }),
            Some(f) => Err(format!("The following resource(s) failed to {word}: [{}]. ", f.names.join(", "))),
        };
        match (result, new) {
            (Ok(()), true) => self.status(id, "CREATE_COMPLETE", ""),
            (Ok(()), false) => {
                self.status(id, "UPDATE_COMPLETE_CLEANUP_IN_PROGRESS", "");
                // The stack is what it should be, even if something old cannot be deleted.
                self.discard(id, gone, false).await;
                self.edit(id, |v| v["undo"] = Value::Null);
                self.status(id, "UPDATE_COMPLETE", "");
            }
            (Err(why), true) => {
                // Someone who deletes the stack meanwhile takes care of what there is.
                if plan.on_failure == "DO_NOTHING" || stop.load(Relaxed) { return self.status(id, "CREATE_FAILED", &why) }
                let (delete, all) = (plan.on_failure == "DELETE", self.held(id));
                self.status(id, if delete { "DELETE_IN_PROGRESS" } else { "ROLLBACK_IN_PROGRESS" }, &format!("{why}{} requested by user.", if delete { "Delete" } else { "Rollback" }));
                let bad = self.discard(id, all, true).await;
                let state = if delete { "DELETE" } else { "ROLLBACK" };
                if bad.is_empty() { self.status(id, &format!("{state}_COMPLETE"), "") } else { self.status(id, &format!("{state}_FAILED"), &format!("The following resource(s) failed to delete: [{}]. ", bad.join(", "))) }
            }
            (Err(why), false) => {
                if plan.on_failure == "DO_NOTHING" { self.edit(id, |v| v["disable_rollback"] = json!(true)); return self.status(id, "UPDATE_FAILED", &why) }
                self.status(id, "UPDATE_ROLLBACK_IN_PROGRESS", &why);
                self.roll_back(id, &[]).await;
            }
        }
    }

    /// Works out the outputs, and writes down what the stack now is.
    fn finish(&self, id: &str, plan: &Plan, new: bool) -> std::result::Result<(), String> {
        let v = self.stack(id).ok_or("The stack is gone")?;
        let mut c = plan.context.clone();
        c.resources = v["resources"].as_object().cloned().unwrap_or_default();
        let (outputs, exports) = plan.outputs(&c)?;
        let place = id.split(":stack/").next().unwrap_or("");
        for o in self.kv.under(STACK, place).map_err(|e| e.message)?.iter().filter(|o| o["id"] != id && o["status"] != "DELETE_COMPLETE") {
            if let Some(e) = exports.keys().find(|e| !o["exports"][e.as_str()].is_null()) { return Err(format!("Export with name {e} is already exported by stack {}. ", s(o, "name"))) }
            if !new && let Some(e) = list(&o["imports"]).filter_map(Value::as_str).find(|e| !v["exports"][*e].is_null() && exports.get(*e) != Some(&v["exports"][*e])) { return Err(format!("Export {e} cannot be updated as it is in use by {}. ", s(o, "name"))) }
        }
        self.edit(id, |v| {
            (v["outputs"], v["exports"], v["imports"], v["parameters"], v["tags"], v["capabilities"], v["description"], v["hidden"]) =
                (json!(outputs), json!(exports), json!(plan.imports), json!(plan.parameters), json!(plan.tags), plan.capabilities.clone(), plan.description.clone(), plan.hidden());
        });
        self.kv.put(TEXT, id, &json!({"body": plan.body, "used": plan.template})).map_err(|e| e.message)
    }

    /// The resources a stack has, ready to be deleted.
    fn held(&self, id: &str) -> Vec<Gone> {
        self.stack(id).and_then(|v| v["resources"].as_object().cloned()).unwrap_or_default().into_iter().collect()
    }

    /// Creates and changes resources, each as soon as those it needs are ready.
    async fn apply(self: &Arc<Self>, id: &str, plan: &Arc<Plan>, stop: &Arc<AtomicBool>) -> (Vec<Gone>, Option<Failure>) {
        let old = self.stack(id).and_then(|v| v["resources"].as_object().cloned()).unwrap_or_default();
        let mut c = plan.context.clone();
        let mut left: Vec<String> = order(&plan.resources).unwrap_or_default();
        let (mut gone, mut failed): (Vec<Gone>, Vec<String>) = (vec![], vec![]);
        let mut running: JoinSet<(String, Value, bool, std::result::Result<Made, String>)> = JoinSet::new();
        loop {
            if failed.is_empty() && !stop.load(Relaxed) {
                let ready: Vec<String> = left.iter().filter(|n| list(&plan.resources[*n]["deps"]).all(|d| c.resources.contains_key(d.as_str().unwrap_or("")))).take(AT_ONCE.saturating_sub(running.len())).cloned().collect();
                let mut skipped = false;
                for n in ready {
                    left.retain(|l| *l != n);
                    let r = &plan.resources[&n];
                    let was = old.get(&n);
                    let mut x = json!({"type": r["type"], "deps": r["deps"], "policy": r["policy"], "replace_policy": r["replace_policy"], "metadata": r["metadata"], "at": iso(now_ms())});
                    let props = match plan.props(&c, &n) {
                        Ok(p) => p,
                        Err(e) => { self.event(id, &n, "", s(r, "type"), if was.is_some() { "UPDATE_FAILED" } else { "CREATE_FAILED" }, &e, &Value::Null); failed.push(n); break }
                    };
                    x["props"] = props;
                    let mut keep = was.cloned();
                    if let Some(w) = was {
                        let diff = differs(&w["props"], &x["props"]);
                        if w["type"] == r["type"] && diff.is_empty() && !s(w, "status").ends_with("_FAILED") {
                            for k in ["id", "attrs", "status", "reason", "at"] { x[k] = w[k].clone(); }
                            self.edit(id, |v| v["resources"][&n] = x.clone());
                            c.resources.insert(n, x);
                            skipped = true;
                            continue;
                        }
                        let kind = catalog::find(s(r, "type"));
                        if w["type"] != r["type"] || diff.iter().any(|p| kind.is_some_and(|k| k.needs_new(p))) || w["id"] == "" {
                            keep = None;
                            if w["id"] != "" { gone.push((n.clone(), w.clone())); }
                        }
                    }
                    let (word, replaced) = (if was.is_some() { "UPDATE" } else { "CREATE" }, was.is_some() && keep.is_none());
                    let physical = was.map_or("", |w| s(w, "id")).to_string();
                    self.event(id, &n, &physical, s(r, "type"), &format!("{word}_IN_PROGRESS"), if replaced { "Requested update requires the creation of a new physical resource; hence creating one." } else { "" }, &x["props"]);
                    if keep.is_none() { x["fresh"] = json!(true); }
                    self.edit(id, |v| { let mut y = x.clone(); (y["id"], y["attrs"], y["status"]) = (json!(if keep.is_some() { physical.as_str() } else { "" }), keep.as_ref().map_or(json!({}), |k| k["attrs"].clone()), json!(format!("{word}_IN_PROGRESS"))); v["resources"][&n] = y; });
                    let (me, id, stop) = (self.clone(), id.to_string(), stop.clone());
                    running.spawn(async move {
                        let r = me.one(&id, &n, &x, keep.as_ref(), &stop).await;
                        (n, x, was_there(&word), r)
                    });
                }
                // Something new may be ready now.
                if skipped { continue }
            }
            let Some(done) = running.join_next().await else { break };
            let Ok((n, mut x, there, r)) = done else { failed.push("unknown".into()); continue };
            let word = if there { "UPDATE" } else { "CREATE" };
            x["at"] = json!(iso(now_ms()));
            match r {
                Ok(m) => {
                    (x["id"], x["attrs"], x["status"]) = (json!(m.id), m.attrs, json!(format!("{word}_COMPLETE")));
                    self.edit(id, |v| v["resources"][&n] = x.clone());
                    self.event(id, &n, s(&x, "id"), s(&x, "type"), s(&x, "status"), "", &x["props"]);
                    c.resources.insert(n, x);
                }
                Err(e) => {
                    let mut physical = String::new();
                    self.edit(id, |v| { let r = &mut v["resources"][&n]; (r["status"], r["reason"], r["at"]) = (json!(format!("{word}_FAILED")), json!(e), x["at"].clone()); physical = s(r, "id").into(); });
                    self.event(id, &n, &physical, s(&x, "type"), &format!("{word}_FAILED"), &e, &x["props"]);
                    failed.push(n);
                }
            }
        }
        if !failed.is_empty() || !left.is_empty() {
            let stopped = failed.is_empty();
            return (gone, Some(Failure { names: failed, stopped }));
        }
        for (n, r) in old { if !plan.resources.contains_key(&n) { gone.push((n, r)); } }
        (gone, None)
    }

    /// Creates or changes one resource.
    async fn one(self: &Arc<Self>, id: &str, n: &str, x: &Value, old: Option<&Value>, stop: &AtomicBool) -> std::result::Result<Made, String> {
        let mut p: Vec<&str> = id.split([':', '/']).collect();
        p.resize(8, "");
        let d = Do { cfn: self, region: p[3], account: p[4], stack: p[6], stack_id: id, logical: n, kind: s(x, "type"), stop: Some(stop) };
        let props = self.secrets(&x["props"], p[3], p[4]).await?;
        match old {
            None => d.put(&props, None).await,
            Some(o) => {
                let before = self.secrets(&o["props"], p[3], p[4]).await.unwrap_or_else(|_| o["props"].clone());
                let m = d.put(&props, Some(Old { id: s(o, "id"), props: &before, attrs: &o["attrs"] })).await?;
                d.retag(&m, &props, &before["Tags"]).await?;
                Ok(m)
            }
        }
    }

    /// Puts values in place of `{{resolve:ssm:name}}` and `{{resolve:secretsmanager:name}}`. They are never saved with the stack.
    async fn secrets(&self, v: &Value, region: &str, account: &str) -> std::result::Result<Value, String> {
        let whole = v.to_string();
        if !whole.contains("{{resolve:") { return Ok(v.clone()) }
        let mut known = HashMap::new();
        let find = regex_lite::Regex::new(r"\{\{resolve:(ssm|ssm-secure|secretsmanager):([^{}]*)\}\}").unwrap();
        for c in find.captures_iter(&whole) {
            if known.contains_key(&c[0]) { continue }
            let value = if &c[1] == "secretsmanager" {
                // An ARN has colons of its own.
                let parts: Vec<&str> = c[2].split(':').collect();
                let n = if c[2].starts_with("arn:") { 7.min(parts.len()) } else { 1 };
                let at = |i: usize| parts.get(n + i).copied().filter(|p| !p.is_empty());
                let mut ask = json!({"SecretId": parts[..n].join(":")});
                if let Some(x) = at(2) { ask["VersionStage"] = json!(x); }
                if let Some(x) = at(3) { ask["VersionId"] = json!(x); }
                let r = self.own.json("secretsmanager", "GetSecretValue", region, account, &ask).await.map_err(|(c, m)| format!("{m} (Service: secretsmanager; Error Code: {c})"))?;
                let whole = s(&r, "SecretString").to_string();
                match at(1) { None => whole, Some(k) => serde_json::from_str::<Value>(&whole).ok().and_then(|v| text(&v[k])).ok_or_else(|| format!("Could not find a value associated with JSONKey {k} in the secret"))? }
            } else {
                let r = self.own.json("ssm", "GetParameter", region, account, &json!({"Name": &c[2], "WithDecryption": true})).await.map_err(|_| format!("Parameters: [{}] cannot be found.", &c[2]))?;
                s(&r["Parameter"], "Value").to_string()
            };
            known.insert(c[0].to_string(), value);
        }
        fn fill(v: &Value, known: &HashMap<String, String>) -> Value {
            match v {
                Value::String(t) if t.contains("{{resolve:") => json!(known.iter().fold(t.clone(), |t, (k, x)| t.replace(k, x))),
                Value::Object(o) => o.iter().map(|(k, v)| (k.clone(), fill(v, known))).collect::<Map<_, _>>().into(),
                Value::Array(a) => a.iter().map(|v| fill(v, known)).collect(),
                v => v.clone(),
            }
        }
        Ok(fill(v, &known))
    }

    /// Deletes resources, those that need others first. Returns the names of those that could not be deleted.
    async fn discard(self: &Arc<Self>, id: &str, all: Vec<Gone>, whole: bool) -> Vec<String> {
        let mut left: Vec<(usize, Gone)> = all.into_iter().enumerate().collect();
        let (mut waits, mut bad): (BTreeMap<usize, Gone>, Vec<String>) = (BTreeMap::new(), vec![]);
        let mut running: JoinSet<(usize, std::result::Result<(), String>)> = JoinSet::new();
        let drop_it = |n: &str, r: &Value| self.edit(id, |v| if let Some(o) = v["resources"].as_object_mut() && o.get(n).is_some_and(|h| h["id"] == r["id"]) { o.shift_remove(n); });
        loop {
            let used = |n: &str, left: &[(usize, Gone)], waits: &BTreeMap<usize, Gone>| left.iter().map(|x| &x.1).chain(waits.values()).any(|(m, r)| m != n && list(&r["deps"]).any(|d| d == n));
            let ready: Vec<usize> = left.iter().filter(|(_, (n, _))| !used(n, &left, &waits)).map(|x| x.0).take(AT_ONCE.saturating_sub(running.len())).collect();
            for i in ready {
                let at = left.iter().position(|x| x.0 == i).unwrap();
                let (n, r) = left.remove(at).1;
                let kept = r["policy"] == "Retain" || (r["policy"] == "RetainExceptOnCreate" && !(whole && s(&r, "status").starts_with("CREATE") && self.stack(id).is_some_and(|v| v["status"] == "ROLLBACK_IN_PROGRESS")));
                if kept || s(&r, "id").is_empty() {
                    if kept { self.event(id, &n, s(&r, "id"), s(&r, "type"), "DELETE_SKIPPED", "", &Value::Null); }
                    drop_it(&n, &r);
                    waits.insert(i, (n, r));
                    running.spawn(async move { (i, Ok(())) });
                    continue;
                }
                self.event(id, &n, s(&r, "id"), s(&r, "type"), "DELETE_IN_PROGRESS", "", &Value::Null);
                if whole { self.edit(id, |v| if v["resources"][&n].is_object() { v["resources"][&n]["status"] = json!("DELETE_IN_PROGRESS"); }); }
                let (me, id, item) = (self.clone(), id.to_string(), (n.clone(), r.clone()));
                waits.insert(i, (n, r));
                running.spawn(async move { (i, me.remove(&id, &item).await) });
            }
            let Some(done) = running.join_next().await else { break };
            let Ok((i, r)) = done else { continue };
            let (n, x) = waits[&i].clone();
            match r {
                Ok(()) => {
                    if !s(&x, "id").is_empty() && x["policy"] != "Retain" && x["policy"] != "RetainExceptOnCreate" { self.event(id, &n, s(&x, "id"), s(&x, "type"), "DELETE_COMPLETE", "", &Value::Null); }
                    drop_it(&n, &x);
                    waits.remove(&i);
                }
                // It stays in `waits`, so what it needs stays too.
                Err(e) => {
                    self.event(id, &n, s(&x, "id"), s(&x, "type"), "DELETE_FAILED", &e, &Value::Null);
                    if whole { self.edit(id, |v| if v["resources"][&n].is_object() { (v["resources"][&n]["status"], v["resources"][&n]["reason"]) = (json!("DELETE_FAILED"), json!(e)); }); }
                    bad.push(n);
                }
            }
        }
        bad
    }

    async fn remove(self: &Arc<Self>, id: &str, (n, r): &Gone) -> std::result::Result<(), String> {
        let mut p: Vec<&str> = id.split([':', '/']).collect();
        p.resize(8, "");
        let props = self.secrets(&r["props"], p[3], p[4]).await.unwrap_or_else(|_| r["props"].clone());
        Do { cfn: self, region: p[3], account: p[4], stack: p[6], stack_id: id, logical: n, kind: s(r, "type"), stop: None }.delete(s(r, "id"), &props).await
    }

    /// Undoes an update: puts back old settings, then deletes what was new.
    async fn roll_back(self: &Arc<Self>, id: &str, skip: &[String]) {
        let Some(v) = self.stack(id) else { return };
        let (now, before) = (v["resources"].as_object().cloned().unwrap_or_default(), v["undo"].as_object().cloned().unwrap_or_default());
        let (mut gone, mut bad): (Vec<Gone>, Vec<String>) = (vec![], vec![]);
        let never = AtomicBool::new(false);
        let names: BTreeMap<String, Value> = before.clone().into_iter().collect();
        for n in order(&names).unwrap_or_else(|_| names.keys().cloned().collect()) {
            let (b, x) = (&before[&n], &now[&n]);
            if now.get(&n).is_none() || skip.contains(&n) { self.edit(id, |v| v["resources"][&n] = b.clone()); continue }
            let replaced = x["fresh"] == true && x["id"] != b["id"];
            if replaced { gone.push((n.clone(), x.clone())); }
            if !replaced && (!differs(&x["props"], &b["props"]).is_empty() || s(x, "status") == "UPDATE_FAILED") {
                self.event(id, &n, s(b, "id"), s(b, "type"), "UPDATE_IN_PROGRESS", "", &b["props"]);
                match self.one(id, &n, b, Some(x), &never).await {
                    Ok(_) => self.event(id, &n, s(b, "id"), s(b, "type"), "UPDATE_COMPLETE", "", &b["props"]),
                    Err(e) => { self.event(id, &n, s(b, "id"), s(b, "type"), "UPDATE_FAILED", &e, &b["props"]); bad.push(n); continue }
                }
            }
            self.edit(id, |v| v["resources"][&n] = b.clone());
        }
        if !bad.is_empty() { return self.status(id, "UPDATE_ROLLBACK_FAILED", &format!("The following resource(s) failed to update: [{}]. ", bad.join(", "))) }
        self.status(id, "UPDATE_ROLLBACK_COMPLETE_CLEANUP_IN_PROGRESS", "");
        gone.extend(now.into_iter().filter(|(n, _)| !before.contains_key(n)));
        for (n, _) in &gone { if !before.contains_key(n) { self.edit(id, |v| { v["resources"].as_object_mut().unwrap().shift_remove(n); }); } }
        self.discard(id, gone, false).await;
        self.edit(id, |v| v["undo"] = Value::Null);
        self.status(id, "UPDATE_ROLLBACK_COMPLETE", "");
    }

    pub(super) fn start_rollback(self: &Arc<Self>, id: &str, skip: Vec<String>) {
        let stop = self.begin(id);
        self.status(id, "UPDATE_ROLLBACK_IN_PROGRESS", "User Initiated");
        let (me, id) = (self.clone(), id.to_string());
        tokio::spawn(async move {
            me.roll_back(&id, &skip).await;
            me.end(&id, &stop);
        });
    }

    pub(super) fn start_delete(self: &Arc<Self>, id: &str, keep: Vec<String>, force: bool) {
        let (me, id) = (self.clone(), id.to_string());
        if self.stack(&id).is_some_and(|v| v["status"] == "DELETE_IN_PROGRESS") { return }
        // Work on the stack stops first. Its status changes now, so nobody starts anything else.
        let old = lock(&self.busy).get(&id).cloned();
        if let Some(o) = &old { o.store(true, Relaxed); }
        self.edit(&id, |v| (v["operation"], v["operation_type"]) = (json!(uuid::Uuid::new_v4().to_string()), json!("DELETE_STACK")));
        if old.is_none() { self.status(&id, "DELETE_IN_PROGRESS", "User Initiated"); }
        tokio::spawn(async move {
            if old.is_some() {
                while lock(&me.busy).contains_key(&id) { tokio::time::sleep(Duration::from_millis(50)).await; }
                if me.stack(&id).is_none_or(|v| v["status"] == "DELETE_COMPLETE") { return }
                me.status(&id, "DELETE_IN_PROGRESS", "User Initiated");
            }
            let stop = me.begin(&id);
            let (kept, all): (Vec<Gone>, Vec<Gone>) = me.held(&id).into_iter().partition(|(n, _)| keep.contains(n));
            for (n, r) in kept {
                me.event(&id, &n, s(&r, "id"), s(&r, "type"), "DELETE_SKIPPED", "", &Value::Null);
                me.edit(&id, |v| { v["resources"].as_object_mut().unwrap().shift_remove(&n); });
            }
            let bad = me.discard(&id, all, true).await;
            if bad.is_empty() || force {
                me.edit(&id, |v| (v["exports"], v["imports"]) = (json!({}), json!([])));
                me.status(&id, "DELETE_COMPLETE", "");
                for c in me.kv.list(CHANGE).unwrap_or_default() { if c["StackId"] == id.as_str() { let _ = me.kv.delete(CHANGE, s(&c, "ChangeSetId")); } }
            } else {
                me.status(&id, "DELETE_FAILED", &format!("The following resource(s) failed to delete: [{}]. ", bad.join(", ")));
            }
            me.end(&id, &stop);
        });
    }
}

fn was_there(word: &str) -> bool {
    word == "UPDATE"
}

impl Plan {
    /// Parameters whose values are not shown.
    fn hidden(&self) -> Value {
        self.template["Parameters"].as_object().into_iter().flatten().filter(|(_, p)| yes(&p["NoEcho"])).map(|p| json!(p.0)).collect()
    }
}
