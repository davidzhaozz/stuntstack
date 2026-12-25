//! Parameter Store, the part of Systems Manager that applications use.
use crate::{Scope, awsjson, error::{AwsError, Result}, kms::Kms, kv::Kv, secrets::Secrets, util::now_ms};
use axum::{body::Body, http::{Request, Response}};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const KIND: &str = "ssm-parameter";

pub struct Ssm {
    kv: Arc<Kv>,
    kms: Arc<Kms>,
    secrets: Arc<Secrets>,
    lock: Mutex<()>,
}

fn error(code: &'static str, m: impl Into<String>) -> AwsError {
    AwsError::new(400, code, m)
}
fn bad(m: impl Into<String>) -> AwsError {
    error("ValidationException", m)
}
fn need<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().filter(|s| !s.is_empty()).ok_or_else(|| bad(format!("{k} must be given")))
}
fn latest(p: &Value) -> &Value {
    p["versions"].as_array().and_then(|v| v.last()).unwrap_or(&Value::Null)
}

impl Ssm {
    pub fn new(kv: Arc<Kv>, kms: Arc<Kms>, secrets: Arc<Secrets>) -> Arc<Ssm> {
        Arc::new(Ssm { kv, kms, secrets, lock: Mutex::default() })
    }

    pub async fn handle(&self, req: Request<Body>, scope: &Scope) -> Response<Body> {
        let r = match awsjson::read(req, 1 << 20).await {
            Ok((op, input)) => self.call(&op, &input, scope),
            Err(e) => Err(e),
        };
        r.map_or_else(|e| e.json_response(), |v| awsjson::reply(&v))
    }

    fn id(scope: &Scope, name: &str) -> String {
        format!("{}/{}/{name}", scope.region, scope.account())
    }
    fn arn(scope: &Scope, name: &str) -> String {
        format!("arn:aws:ssm:{}:{}:parameter{}{name}", scope.region, scope.account(), if name.starts_with('/') { "" } else { "/" })
    }
    fn save(&self, p: &Value, scope: &Scope) -> Result<()> {
        self.kv.put(KIND, &Self::id(scope, p["name"].as_str().unwrap_or("")), p)
    }

    /// Finds a parameter by name or ARN.
    fn find(&self, name: &str, scope: &Scope) -> Result<Value> {
        let found = match name.split_once(":parameter/") {
            None => self.kv.get(KIND, &Self::id(scope, name))?,
            Some((_, n)) => match self.kv.get(KIND, &Self::id(scope, &format!("/{n}")))? {
                None => self.kv.get(KIND, &Self::id(scope, n))?,
                p => p,
            },
        };
        found.ok_or_else(|| error("ParameterNotFound", format!("Parameter {name} not found.")))
    }

    /// Splits off a version or label: `name:3`, `name:prod`.
    fn select(name: &str) -> (&str, Option<&str>) {
        let at = if name.starts_with("arn:") { name.find(":parameter").map_or(0, |i| i + 1) } else { 0 };
        match name[at..].split_once(':') {
            Some((n, s)) => (&name[..at + n.len()], Some(s)),
            None => (name, None),
        }
    }

    fn value(&self, p: &Value, v: &Value, decrypt: bool, scope: &Scope) -> Result<Value> {
        if v["type"] != "SecureString" || !decrypt {
            return Ok(v["value"].clone());
        }
        let plain = self.kms.decrypt_for(v["value"].as_str().unwrap_or(""), &json!({"PARAMETER_ARN": Self::arn(scope, p["name"].as_str().unwrap_or(""))}), scope)?;
        Ok(json!(String::from_utf8_lossy(&plain)))
    }

    fn get(&self, asked: &str, decrypt: bool, scope: &Scope) -> Result<Value> {
        if let Some(id) = asked.strip_prefix("/aws/reference/secretsmanager/") {
            if !decrypt {
                return Err(bad("WithDecryption flag must be True for retrieving a Secret Manager secret."));
            }
            let s = self.secrets.read(id, scope).map_err(|e| if e.code == "ResourceNotFoundException" { error("ParameterNotFound", format!("An error occurred (ParameterNotFound) when referencing Secrets Manager: Secret {asked} not found.")) } else { e })?;
            return Ok(json!({"Name": asked, "Type": "SecureString", "Value": s["SecretString"], "Version": 0, "SourceResult": s.to_string(), "LastModifiedDate": s["CreatedDate"], "ARN": s["ARN"], "DataType": "text"}));
        }
        let (name, selector) = Self::select(asked);
        let p = self.find(name, scope)?;
        let versions = p["versions"].as_array().unwrap();
        let v = match selector {
            None => versions.last(),
            Some(s) => versions.iter().find(|v| v["version"].to_string() == s || v["labels"].as_array().is_some_and(|l| l.iter().any(|x| x == s))),
        }
        .ok_or_else(|| error("ParameterVersionNotFound", format!("Systems Manager could not find version {} of {name}. Verify the version and try again.", selector.unwrap_or(""))))?;
        let mut out = json!({"Name": p["name"], "Type": v["type"], "Value": self.value(&p, v, decrypt, scope)?, "Version": v["version"], "LastModifiedDate": v["at"].as_i64().unwrap_or(0) as f64 / 1000.0, "ARN": Self::arn(scope, p["name"].as_str().unwrap_or("")), "DataType": "text"});
        if let Some(s) = selector {
            out["Selector"] = json!(format!(":{s}"));
        }
        Ok(out)
    }

    pub fn put(&self, input: &Value, scope: &Scope) -> Result<Value> {
        let name = need(input, "Name")?;
        let value = need(input, "Value")?;
        if name.len() > 1011 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-/".contains(&b)) {
            return Err(bad("Parameter name: can only use letters, numbers and the symbols . - _ / (a / separates levels)"));
        }
        if name.contains('/') && !name.starts_with('/') {
            return Err(bad("Parameter name must be a fully qualified name: a name with levels has to start with /"));
        }
        let first = name.trim_start_matches('/').to_lowercase();
        if first.starts_with("aws") || first.starts_with("ssm") {
            return Err(if first.starts_with("aws") { error("AccessDeniedException", format!("No access to reserved parameter name: {name}.")) } else { bad("Parameter name: can't be prefixed with \"ssm\" (case-insensitive).") });
        }
        if name.matches('/').count() > 15 {
            return Err(error("HierarchyLevelLimitExceededException", "A parameter name can have at most 15 levels"));
        }
        if !input["Policies"].is_null() {
            return Err(AwsError::not_implemented("Parameter policies"));
        }
        if input["DataType"].as_str().is_some_and(|d| d != "text") {
            return Err(AwsError::not_implemented("Parameter data types other than text"));
        }
        let old = match self.find(name, scope) {
            Ok(p) => Some(p),
            Err(e) if e.code == "ParameterNotFound" => None,
            Err(e) => return Err(e),
        };
        if old.is_some() && input["Overwrite"] != true {
            return Err(error("ParameterAlreadyExists", "The parameter already exists. To overwrite this value, set the overwrite option in the request to true."));
        }
        if old.is_some() && !input["Tags"].is_null() {
            return Err(bad("Invalid request: tags and overwrite can't be used together. To create a parameter with tags, please remove overwrite flag."));
        }
        let before = old.as_ref().map_or(&Value::Null, latest).clone();
        let kind = input["Type"].as_str().or(before["type"].as_str()).ok_or_else(|| bad("A parameter type is required when you create a parameter."))?;
        if !matches!(kind, "String" | "StringList" | "SecureString") {
            return Err(error("UnsupportedParameterType", format!("The parameter type {kind} is not supported")));
        }
        let tier = match input["Tier"].as_str().or(before["tier"].as_str()).unwrap_or("Standard") {
            "Intelligent-Tiering" if value.len() > 4096 => "Advanced",
            "Intelligent-Tiering" => "Standard",
            t => t,
        };
        let limit = if tier == "Advanced" { 8192 } else { 4096 };
        if value.len() > limit {
            return Err(bad(format!("{tier} tier parameters support a maximum parameter value of {limit} characters.")));
        }
        let pattern = input["AllowedPattern"].as_str().filter(|p| !p.is_empty());
        if let Some(p) = pattern {
            let r = regex_lite::Regex::new(p).map_err(|_| error("InvalidAllowedPatternException", "The pattern is not a valid regular expression"))?;
            if !r.is_match(value) {
                return Err(error("ParameterPatternMismatchException", format!("Parameter value, cannot be validated against allowedPattern: {p}")));
            }
        }
        let version = before["version"].as_i64().unwrap_or(0) + 1;
        let mut v = json!({"version": version, "type": kind, "value": value, "at": now_ms(), "labels": [], "tier": tier, "pattern": pattern, "description": input["Description"].as_str().or(before["description"].as_str())});
        if kind == "SecureString" {
            let key = input["KeyId"].as_str().unwrap_or("alias/aws/ssm");
            let as_invalid_key = |e: AwsError| if e.code == "NotFoundException" { error("InvalidKeyId", e.message) } else { e };
            v["value"] = json!(self.kms.encrypt_for(key, value.as_bytes(), &json!({"PARAMETER_ARN": Self::arn(scope, name)}), scope).map_err(as_invalid_key)?.1);
            v["key"] = json!(key);
        }
        let mut p = old.unwrap_or_else(|| json!({"name": name, "account": scope.account(), "region": scope.region, "versions": [], "tags": input["Tags"].as_array().cloned().unwrap_or_default()}));
        let versions = p["versions"].as_array_mut().unwrap();
        if versions.len() >= 100 {
            if versions[0]["labels"].as_array().is_some_and(|l| !l.is_empty()) {
                return Err(error("ParameterMaxVersionLimitExceeded", "The oldest of the 100 versions has a label, so it cannot be removed to make room"));
            }
            versions.remove(0);
        }
        versions.push(v);
        self.save(&p, scope)?;
        Ok(json!({"Version": version, "Tier": tier}))
    }

    fn all(&self, scope: &Scope) -> Result<Vec<Value>> {
        Ok(self.kv.list(KIND)?.into_iter().filter(|p| p["region"] == scope.region.as_str() && p["account"] == scope.account()).collect())
    }

    fn metadata(p: &Value, v: &Value, scope: &Scope) -> Value {
        let mut out = json!({"Name": p["name"], "Type": v["type"], "LastModifiedDate": v["at"].as_i64().unwrap_or(0) as f64 / 1000.0, "LastModifiedUser": format!("arn:aws:iam::{}:root", scope.account()), "Version": v["version"], "Tier": v["tier"], "Policies": [], "DataType": "text"});
        for (k, x) in [("Description", "description"), ("AllowedPattern", "pattern"), ("KeyId", "key")] {
            if v[x].is_string() {
                out[k] = v[x].clone();
            }
        }
        out
    }

    pub fn call(&self, op: &str, input: &Value, scope: &Scope) -> Result<Value> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let decrypt = input["WithDecryption"] == true;
        let names = || input["Names"].as_array().filter(|n| (1..=10).contains(&n.len())).map(|n| n.iter().filter_map(Value::as_str).collect::<Vec<_>>()).ok_or_else(|| bad("1 validation error detected: Value at 'names' failed to satisfy constraint: Member must have length less than or equal to 10"));
        match op {
            "PutParameter" => self.put(input, scope),
            "GetParameter" => Ok(json!({"Parameter": self.get(need(input, "Name")?, decrypt, scope)?})),
            "GetParameters" => {
                let (mut found, mut missing) = (vec![], vec![]);
                for n in names()? {
                    match self.get(n, decrypt, scope) {
                        Ok(p) => found.push(p),
                        Err(e) if e.code.starts_with("Parameter") => missing.push(n),
                        Err(e) => return Err(e),
                    }
                }
                Ok(json!({"Parameters": found, "InvalidParameters": missing}))
            }
            "GetParametersByPath" => {
                let path = need(input, "Path")?;
                if !path.starts_with('/') {
                    return Err(bad("The parameter doesn't meet the parameter name requirements. The parameter name must begin with a forward slash \"/\"."));
                }
                let mut found = vec![];
                for p in self.all(scope)? {
                    if under(&p, path, input["Recursive"] == true) && filtered(&p, &input["ParameterFilters"])? {
                        found.push(self.get(p["name"].as_str().unwrap_or(""), decrypt, scope)?);
                    }
                }
                page("Parameters", found, input, 10)
            }
            "DescribeParameters" => {
                let mut found = vec![];
                for p in self.all(scope)? {
                    let old = input["Filters"].as_array().into_iter().flatten().map(|f| json!({"Key": f["Key"], "Option": if f["Key"] == "Name" { "BeginsWith" } else { "Equals" }, "Values": f["Values"]})).collect::<Vec<_>>();
                    if filtered(&p, &input["ParameterFilters"])? && filtered(&p, &json!(old))? {
                        let mut m = Self::metadata(&p, latest(&p), scope);
                        m["ARN"] = json!(Self::arn(scope, p["name"].as_str().unwrap_or("")));
                        found.push(m);
                    }
                }
                page("Parameters", found, input, 50)
            }
            "GetParameterHistory" => {
                let p = self.find(need(input, "Name")?, scope)?;
                let mut all = vec![];
                for v in p["versions"].as_array().into_iter().flatten() {
                    let mut m = Self::metadata(&p, v, scope);
                    m["Value"] = self.value(&p, v, decrypt, scope)?;
                    m["Labels"] = v["labels"].clone();
                    all.push(m);
                }
                page("Parameters", all, input, 50)
            }
            "DeleteParameter" => {
                let p = self.find(need(input, "Name")?, scope)?;
                self.kv.delete(KIND, &Self::id(scope, p["name"].as_str().unwrap_or("")))?;
                Ok(json!({}))
            }
            "DeleteParameters" => {
                let (mut gone, mut missing) = (vec![], vec![]);
                for n in names()? {
                    match self.find(n, scope) {
                        Ok(p) => {
                            self.kv.delete(KIND, &Self::id(scope, p["name"].as_str().unwrap_or("")))?;
                            gone.push(n);
                        }
                        Err(_) => missing.push(n),
                    }
                }
                Ok(json!({"DeletedParameters": gone, "InvalidParameters": missing}))
            }
            "LabelParameterVersion" | "UnlabelParameterVersion" => {
                let mut p = self.find(need(input, "Name")?, scope)?;
                let version = input["ParameterVersion"].as_i64().or(latest(&p)["version"].as_i64()).unwrap_or(0);
                let labels: Vec<&str> = input["Labels"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                let valid = |l: &str| l.len() <= 100 && !l.starts_with(|c: char| c.is_ascii_digit()) && !l.to_lowercase().starts_with("aws") && !l.to_lowercase().starts_with("ssm") && l.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b));
                let versions = p["versions"].as_array_mut().unwrap();
                let at = versions.iter().position(|v| v["version"] == version).ok_or_else(|| error("ParameterVersionNotFound", format!("Systems Manager could not find version {version} of the parameter")))?;
                let (mut done, mut invalid) = (vec![], vec![]);
                for l in labels {
                    let held = versions[at]["labels"].as_array().is_some_and(|x| x.iter().any(|x| x == l));
                    if op.starts_with('L') && !valid(l) || op.starts_with('U') && !held {
                        invalid.push(l);
                        continue;
                    }
                    // A label belongs to one version at a time.
                    for v in versions.iter_mut() {
                        v["labels"].as_array_mut().unwrap().retain(|x| x != l);
                    }
                    if op.starts_with('L') {
                        versions[at]["labels"].as_array_mut().unwrap().push(json!(l));
                    }
                    done.push(l);
                }
                self.save(&p, scope)?;
                Ok(if op.starts_with('L') { json!({"InvalidLabels": invalid, "ParameterVersion": version}) } else { json!({"RemovedLabels": done, "InvalidLabels": invalid}) })
            }
            "AddTagsToResource" | "RemoveTagsFromResource" | "ListTagsForResource" => {
                if input["ResourceType"] != "Parameter" {
                    return Err(AwsError::not_implemented("Systems Manager resources other than parameters"));
                }
                let mut p = self.find(need(input, "ResourceId")?, scope).map_err(|_| error("InvalidResourceId", "The resource ID isn't valid. Verify that you entered the correct ID and try again."))?;
                if op == "ListTagsForResource" {
                    return Ok(json!({"TagList": p["tags"]}));
                }
                let new = input["Tags"].as_array().cloned().unwrap_or_default();
                let tags = p["tags"].as_array_mut().unwrap();
                tags.retain(|t| !new.iter().any(|n| n["Key"] == t["Key"]) && !input["TagKeys"].as_array().is_some_and(|k| k.contains(&t["Key"])));
                tags.extend(new);
                self.save(&p, scope)?;
                Ok(json!({}))
            }
            _ => Err(AwsError::not_implemented(format!("ssm:{op}"))),
        }
    }
}

fn under(p: &Value, path: &str, deep: bool) -> bool {
    let base = path.trim_end_matches('/');
    p["name"].as_str().and_then(|n| n.strip_prefix(base)?.strip_prefix('/')).is_some_and(|rest| deep || !rest.contains('/'))
}

fn filtered(p: &Value, filters: &Value) -> Result<bool> {
    let v = latest(p);
    for f in filters.as_array().into_iter().flatten() {
        let key = f["Key"].as_str().unwrap_or("");
        let option = f["Option"].as_str().unwrap_or(if key == "Path" { "OneLevel" } else { "Equals" });
        let values: Vec<&str> = f["Values"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if key == "Path" {
            if !values.iter().any(|path| under(p, path, option == "Recursive")) {
                return Ok(false);
            }
            continue;
        }
        let texts: Vec<&str> = match key {
            "Name" => p["name"].as_str().into_iter().collect(),
            "Type" => v["type"].as_str().into_iter().collect(),
            "KeyId" => v["key"].as_str().into_iter().collect(),
            "Tier" => v["tier"].as_str().into_iter().collect(),
            "Label" => v["labels"].as_array().into_iter().flatten().filter_map(Value::as_str).collect(),
            k if k.starts_with("tag:") => p["tags"].as_array().into_iter().flatten().filter(|t| t["Key"] == k[4..]).filter_map(|t| t["Value"].as_str()).collect(),
            _ => return Err(error("InvalidFilterKey", format!("The filter key {key} is not valid"))),
        };
        let hit = texts.iter().any(|t| values.is_empty() || values.iter().any(|want| match option {
            // A leading slash is optional when matching names.
            "BeginsWith" => t.starts_with(want) || key == "Name" && t.trim_start_matches('/').starts_with(want),
            "Contains" => t.contains(want),
            _ => t == want || key == "Name" && t.trim_start_matches('/') == want.trim_start_matches('/'),
        }));
        if !hit {
            return Ok(false);
        }
    }
    Ok(true)
}

fn page(name: &str, all: Vec<Value>, input: &Value, most: u64) -> Result<Value> {
    let from: usize = input["NextToken"].as_str().map_or(Ok(0), |t| t.parse().map_err(|_| error("InvalidNextToken", "The specified token isn't valid.")))?;
    let limit = input["MaxResults"].as_u64().unwrap_or(most).clamp(1, most) as usize;
    let more = all.len() > from + limit;
    let mut out = json!({});
    out[name] = all.into_iter().skip(from).take(limit).collect();
    if more {
        out["NextToken"] = json!((from + limit).to_string());
    }
    Ok(out)
}
