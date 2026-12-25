//! Secrets Manager. Values are encrypted with KMS, as on AWS.
use crate::{Scope, awsjson, error::{AwsError, Result}, kms::Kms, kv::Kv, util::now_ms};
use axum::{body::Body, http::{Request, Response}};
use base64::{Engine, prelude::BASE64_STANDARD as B64};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const KIND: &str = "secret";
const DAY: i64 = 86_400_000;

pub struct Secrets {
    kv: Arc<Kv>,
    kms: Arc<Kms>,
    lock: Mutex<()>,
}

fn error(code: &'static str, m: impl Into<String>) -> AwsError {
    AwsError::new(400, code, m)
}
fn invalid(m: impl Into<String>) -> AwsError {
    error("InvalidParameterException", m)
}
fn refused(m: impl Into<String>) -> AwsError {
    error("InvalidRequestException", m)
}
fn need<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().filter(|s| !s.is_empty()).ok_or_else(|| invalid(format!("{k} must be given")))
}
fn seconds(v: &Value) -> Value {
    v.as_i64().map_or(Value::Null, |ms| json!(ms as f64 / 1000.0))
}
/// Random characters from a list, without favouring any.
pub fn pick(from: &[char], n: usize) -> Result<String> {
    let mut out = String::new();
    while out.chars().count() < n {
        let mut b = [0u8; 64];
        aws_lc_rs::rand::fill(&mut b).map_err(|_| AwsError::new(500, "InternalServiceError", "No random data"))?;
        let fair = 256 / from.len() * from.len();
        out.extend(b.iter().map(|b| *b as usize).filter(|b| *b < fair).take(n - out.chars().count()).map(|b| from[b % from.len()]));
    }
    Ok(out)
}

impl Secrets {
    pub fn new(kv: Arc<Kv>, kms: Arc<Kms>) -> Arc<Secrets> {
        Arc::new(Secrets { kv, kms, lock: Mutex::default() })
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

    /// Finds a secret by name, ARN, or ARN without its last six characters.
    fn find(&self, id: &str, scope: &Scope) -> Result<Value> {
        let missing = || error("ResourceNotFoundException", "Secrets Manager can't find the specified secret.");
        let found = match id.split_once(":secret:") {
            None => self.kv.get(KIND, &Self::id(scope, id))?,
            Some((_, rest)) => {
                let short = rest.rsplit_once('-').map_or(rest, |p| p.0);
                [short, rest].into_iter().find_map(|n| self.kv.get(KIND, &Self::id(scope, n)).ok().flatten().filter(|s| s["arn"] == id || n == rest))
            }
        };
        let s = found.ok_or_else(missing)?;
        if s["deleted"].as_i64().is_some_and(|at| at < now_ms()) {
            self.kv.delete(KIND, &Self::id(scope, s["name"].as_str().unwrap_or("")))?;
            return Err(missing());
        }
        Ok(s)
    }

    fn live(&self, input: &Value, scope: &Scope) -> Result<Value> {
        let s = self.find(need(input, "SecretId")?, scope)?;
        if !s["deleted"].is_null() {
            return Err(refused("You can't perform this operation on the secret because it was marked for deletion."));
        }
        Ok(s)
    }

    fn save(&self, s: &Value, scope: &Scope) -> Result<()> {
        self.kv.put(KIND, &Self::id(scope, s["name"].as_str().unwrap_or("")), s)
    }

    fn value(&self, s: &Value, id: &str, scope: &Scope) -> Result<Vec<u8>> {
        self.kms.decrypt_for(s["versions"][id]["data"].as_str().unwrap_or(""), &json!({"SecretARN": s["arn"], "SecretVersionId": id}), scope)
    }

    /// Adds a version, and returns its ID.
    fn add(&self, s: &mut Value, input: &Value, stages: Vec<Value>, scope: &Scope) -> Result<String> {
        let (data, binary) = match (input["SecretString"].as_str(), input["SecretBinary"].as_str()) {
            (Some(_), Some(_)) => return Err(invalid("You can't specify both SecretString and SecretBinary")),
            (Some(t), _) => (t.as_bytes().to_vec(), false),
            (_, Some(b)) => (B64.decode(b).map_err(|_| invalid("SecretBinary is not valid base64"))?, true),
            _ => return Err(refused("You must provide either SecretString or SecretBinary.")),
        };
        if data.len() > 65536 {
            return Err(invalid("The secret value is larger than 65536 bytes"));
        }
        let id = input["ClientRequestToken"].as_str().map_or_else(|| uuid::Uuid::new_v4().to_string(), String::from);
        if !(32..=64).contains(&id.len()) {
            return Err(invalid("ClientRequestToken must be 32-64 characters long."));
        }
        // Repeating a request is harmless, but a version never changes.
        if !s["versions"][&id].is_null() {
            if s["versions"][&id]["binary"] == binary && self.value(s, &id, scope)? == data {
                return Ok(id);
            }
            return Err(error("ResourceExistsException", format!("You can't use ClientRequestToken {id} because that value is already in use for a version of secret {}.", s["arn"].as_str().unwrap_or(""))));
        }
        let (key, data) = self.kms.encrypt_for(s["kms"].as_str().unwrap_or("alias/aws/secretsmanager"), &data, &json!({"SecretARN": s["arn"], "SecretVersionId": id}), scope)?;
        s["versions"][&id] = json!({"data": data, "binary": binary, "stages": [], "created": now_ms(), "key": key});
        for stage in stages {
            place(s, stage.as_str().unwrap_or(""), Some(&id));
        }
        s["changed"] = json!(now_ms());
        // Versions without a label are old; AWS keeps about a hundred.
        let versions = s["versions"].as_object_mut().unwrap();
        let old: Vec<String> = versions.iter().filter(|(_, v)| v["stages"].as_array().is_some_and(Vec::is_empty)).map(|(k, _)| k.clone()).collect();
        for k in old.iter().take(old.len().saturating_sub(100)) {
            versions.shift_remove(k);
        }
        Ok(id)
    }

    fn summary(s: &Value) -> Value {
        let stages: serde_json::Map<_, _> = s["versions"].as_object().into_iter().flatten().filter(|(_, v)| v["stages"].as_array().is_some_and(|a| !a.is_empty())).map(|(k, v)| (k.clone(), v["stages"].clone())).collect();
        let mut out = json!({"ARN": s["arn"], "Name": s["name"], "CreatedDate": seconds(&s["created"]), "LastChangedDate": seconds(&s["changed"]), "Tags": s["tags"], "VersionIdsToStages": stages, "SecretVersionsToStages": stages});
        for (k, v) in [("Description", s["description"].clone()), ("KmsKeyId", s["kms"].clone()), ("LastAccessedDate", seconds(&s["accessed"])), ("DeletedDate", seconds(&s["requested"]))] {
            if !v.is_null() && v != "" {
                out[k] = v;
            }
        }
        out
    }

    fn get(&self, input: &Value, scope: &Scope) -> Result<Value> {
        let mut s = self.live(input, scope)?;
        let stage = input["VersionStage"].as_str().unwrap_or("AWSCURRENT");
        let has = |v: &Value, stage: &str| v["stages"].as_array().is_some_and(|a| a.iter().any(|x| x == stage));
        let id = match input["VersionId"].as_str() {
            Some(id) => {
                let v = &s["versions"][id];
                if v.is_null() {
                    return Err(error("ResourceNotFoundException", format!("Secrets Manager can't find the specified secret value for VersionId: {id}")));
                }
                if input["VersionStage"].is_string() && !has(v, stage) {
                    return Err(refused("You provided a VersionStage that is not associated to the provided VersionId."));
                }
                id.to_string()
            }
            None => s["versions"].as_object().into_iter().flatten().find(|(_, v)| has(v, stage)).map(|(k, _)| k.clone())
                .ok_or_else(|| error("ResourceNotFoundException", format!("Secrets Manager can't find the specified secret value for staging label: {stage}")))?,
        };
        let data = self.value(&s, &id, scope)?;
        // AWS records the day of the last read, not the time.
        let today = now_ms() / DAY * DAY;
        if s["accessed"] != today {
            s["accessed"] = json!(today);
            self.save(&s, scope)?;
        }
        let v = &s["versions"][&id];
        let mut out = json!({"ARN": s["arn"], "Name": s["name"], "VersionId": id, "VersionStages": v["stages"], "CreatedDate": seconds(&v["created"])});
        if v["binary"] == true { out["SecretBinary"] = json!(B64.encode(data)) } else { out["SecretString"] = json!(String::from_utf8_lossy(&data)) }
        Ok(out)
    }

    /// The current value as text, for Parameter Store's link to secrets.
    pub fn read(&self, id: &str, scope: &Scope) -> Result<Value> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.get(&json!({"SecretId": id}), scope)
    }

    pub fn call(&self, op: &str, input: &Value, scope: &Scope) -> Result<Value> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let ids = |s: &Value| json!({"ARN": s["arn"], "Name": s["name"]});
        match op {
            "CreateSecret" => {
                let name = need(input, "Name")?;
                if name.len() > 512 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"/_+=.@-!".contains(&b)) {
                    return Err(invalid("Invalid name. Must be a valid name containing alphanumeric characters, or any of the following: -/_+=.@!"));
                }
                if !input["AddReplicaRegions"].is_null() {
                    return Err(AwsError::not_implemented("Copying secrets to other regions"));
                }
                match self.find(name, scope) {
                    Ok(s) if !s["deleted"].is_null() => return Err(refused("You can't create this secret because a secret with this name is already scheduled for deletion.")),
                    Ok(s) => {
                        // A retry of the same request succeeds.
                        let same = input["ClientRequestToken"].as_str().filter(|t| !s["versions"][*t].is_null());
                        if let Some(t) = same && self.value(&s, t, scope)? == input["SecretString"].as_str().unwrap_or("").as_bytes() {
                            let mut out = ids(&s);
                            out["VersionId"] = json!(t);
                            return Ok(out);
                        }
                        return Err(error("ResourceExistsException", format!("The operation failed because the secret {name} already exists.")));
                    }
                    Err(e) if e.code != "ResourceNotFoundException" => return Err(e),
                    _ => {}
                }
                let letters: Vec<char> = ('a'..='z').chain('A'..='Z').chain('0'..='9').collect();
                let mut s = json!({
                    "name": name, "arn": format!("arn:aws:secretsmanager:{}:{}:secret:{name}-{}", scope.region, scope.account(), pick(&letters, 6)?), "description": input["Description"], "kms": input["KmsKeyId"],
                    "created": now_ms(), "changed": now_ms(), "accessed": null, "deleted": null, "tags": input["Tags"].as_array().cloned().unwrap_or_default(), "policy": null, "versions": {}
                });
                let mut out = ids(&s);
                if !input["SecretString"].is_null() || !input["SecretBinary"].is_null() {
                    out["VersionId"] = json!(self.add(&mut s, input, vec![json!("AWSCURRENT")], scope)?);
                }
                self.save(&s, scope)?;
                Ok(out)
            }
            "GetSecretValue" => self.get(input, scope),
            "BatchGetSecretValue" => {
                let wanted: Vec<String> = match input["SecretIdList"].as_array() {
                    Some(l) => l.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
                    None => self.list(input, scope)?.iter().filter(|s| s["deleted"].is_null()).filter_map(|s| s["name"].as_str().map(String::from)).collect(),
                };
                if wanted.len() > 20 && !input["SecretIdList"].is_null() {
                    return Err(invalid("SecretIdList can have at most 20 entries"));
                }
                let (mut values, mut errors) = (vec![], vec![]);
                let from = start(input)?;
                let limit = input["MaxResults"].as_u64().unwrap_or(20).clamp(1, 20) as usize;
                for id in wanted.iter().skip(from).take(limit) {
                    match self.get(&json!({"SecretId": id}), scope) {
                        Ok(v) => values.push(v),
                        Err(e) => errors.push(json!({"SecretId": id, "ErrorCode": e.code, "Message": e.message})),
                    }
                }
                let mut out = json!({"SecretValues": values, "Errors": errors});
                if wanted.len() > from + limit {
                    out["NextToken"] = json!((from + limit).to_string());
                }
                Ok(out)
            }
            "PutSecretValue" => {
                let mut s = self.live(input, scope)?;
                let stages = input["VersionStages"].as_array().cloned().unwrap_or(vec![json!("AWSCURRENT")]);
                let id = self.add(&mut s, input, stages, scope)?;
                self.save(&s, scope)?;
                let mut out = ids(&s);
                out["VersionStages"] = s["versions"][&id]["stages"].clone();
                out["VersionId"] = json!(id);
                Ok(out)
            }
            "UpdateSecret" => {
                let mut s = self.live(input, scope)?;
                for (from, to) in [("Description", "description"), ("KmsKeyId", "kms")] {
                    if !input[from].is_null() {
                        s[to] = input[from].clone();
                        s["changed"] = json!(now_ms());
                    }
                }
                let mut out = ids(&s);
                if !input["SecretString"].is_null() || !input["SecretBinary"].is_null() {
                    out["VersionId"] = json!(self.add(&mut s, input, vec![json!("AWSCURRENT")], scope)?);
                }
                self.save(&s, scope)?;
                Ok(out)
            }
            "DescribeSecret" => Ok(Self::summary(&self.find(need(input, "SecretId")?, scope)?)),
            "ListSecrets" => {
                let all = self.list(input, scope)?;
                let from = start(input)?;
                let limit = input["MaxResults"].as_u64().unwrap_or(100).clamp(1, 100) as usize;
                let mut out = json!({"SecretList": all.iter().skip(from).take(limit).map(Self::summary).collect::<Vec<_>>()});
                if all.len() > from + limit {
                    out["NextToken"] = json!((from + limit).to_string());
                }
                Ok(out)
            }
            "ListSecretVersionIds" => {
                let s = self.find(need(input, "SecretId")?, scope)?;
                let all: Vec<_> = s["versions"].as_object().into_iter().flatten().filter(|(_, v)| input["IncludeDeprecated"] == true || v["stages"].as_array().is_some_and(|a| !a.is_empty()))
                    .map(|(k, v)| json!({"VersionId": k, "VersionStages": v["stages"], "CreatedDate": seconds(&v["created"]), "KmsKeyIds": [v["key"]]})).collect();
                let mut out = ids(&s);
                out["Versions"] = json!(all);
                Ok(out)
            }
            "UpdateSecretVersionStage" => {
                let mut s = self.live(input, scope)?;
                let stage = need(input, "VersionStage")?;
                let holder = s["versions"].as_object().into_iter().flatten().find(|(_, v)| v["stages"].as_array().is_some_and(|a| a.iter().any(|x| x == stage))).map(|(k, _)| k.clone());
                let (to, from) = (input["MoveToVersionId"].as_str(), input["RemoveFromVersionId"].as_str());
                if let Some(id) = to.into_iter().chain(from).find(|id| s["versions"][*id].is_null()) {
                    return Err(error("ResourceNotFoundException", format!("Secrets Manager can't find the specified secret value for VersionId: {id}")));
                }
                if to.is_none() && stage == "AWSCURRENT" {
                    return Err(invalid("You can only move staging label AWSCURRENT to a different secret version. It can't be completely removed."));
                }
                if let Some(h) = holder.as_deref().filter(|h| Some(*h) != from && Some(*h) != to) {
                    return Err(invalid(format!("The parameter RemoveFromVersionId can't be empty. Staging label {stage} is currently attached to version {h}, so you must explicitly reference that version in RemoveFromVersionId.")));
                }
                place(&mut s, stage, to);
                s["changed"] = json!(now_ms());
                self.save(&s, scope)?;
                Ok(ids(&s))
            }
            "DeleteSecret" => {
                let force = input["ForceDeleteWithoutRecovery"] == true;
                let days = input["RecoveryWindowInDays"].as_i64();
                if force && days.is_some() {
                    return Err(invalid("You can't use ForceDeleteWithoutRecovery in conjunction with RecoveryWindowInDays."));
                }
                if days.is_some_and(|d| !(7..=30).contains(&d)) {
                    return Err(invalid("RecoveryWindowInDays value must be between 7 and 30 days (inclusive)."));
                }
                let mut s = if force { self.find(need(input, "SecretId")?, scope)? } else { self.live(input, scope)? };
                let at = now_ms() + if force { 0 } else { days.unwrap_or(30) * DAY };
                if force {
                    self.kv.delete(KIND, &Self::id(scope, s["name"].as_str().unwrap_or("")))?;
                } else {
                    s["deleted"] = json!(at);
                    s["requested"] = json!(now_ms());
                    self.save(&s, scope)?;
                }
                let mut out = ids(&s);
                out["DeletionDate"] = seconds(&json!(at));
                Ok(out)
            }
            "RestoreSecret" => {
                let mut s = self.find(need(input, "SecretId")?, scope)?;
                s["deleted"] = Value::Null;
                s["requested"] = Value::Null;
                self.save(&s, scope)?;
                Ok(ids(&s))
            }
            "TagResource" | "UntagResource" => {
                let mut s = self.live(input, scope)?;
                let new = input["Tags"].as_array().cloned().unwrap_or_default();
                let tags = s["tags"].as_array_mut().unwrap();
                tags.retain(|t| !new.iter().any(|n| n["Key"] == t["Key"]) && !input["TagKeys"].as_array().is_some_and(|k| k.contains(&t["Key"])));
                tags.extend(new);
                self.save(&s, scope)?;
                Ok(json!({}))
            }
            "GetResourcePolicy" | "PutResourcePolicy" | "DeleteResourcePolicy" => {
                let mut s = self.live(input, scope)?;
                let mut out = ids(&s);
                if op == "GetResourcePolicy" {
                    if s["policy"].is_string() {
                        out["ResourcePolicy"] = s["policy"].clone();
                    }
                    return Ok(out);
                }
                s["policy"] = if op == "PutResourcePolicy" {
                    let p = need(input, "ResourcePolicy")?;
                    serde_json::from_str::<Value>(p).map_err(|_| error("MalformedPolicyDocumentException", "This resource policy contains invalid Json."))?;
                    json!(p)
                } else { Value::Null };
                self.save(&s, scope)?;
                Ok(out)
            }
            "GetRandomPassword" => password(input),
            // Rotation runs a Lambda function on a schedule.
            _ => Err(AwsError::not_implemented(format!("secretsmanager:{op}"))),
        }
    }

    fn list(&self, input: &Value, scope: &Scope) -> Result<Vec<Value>> {
        let prefix = format!("arn:aws:secretsmanager:{}:{}:", scope.region, scope.account());
        let mut all: Vec<Value> = self.kv.list(KIND)?.into_iter().filter(|s| s["arn"].as_str().is_some_and(|a| a.starts_with(&prefix)) && !s["deleted"].as_i64().is_some_and(|at| at < now_ms())).collect();
        all.retain(|s| input["IncludePlannedDeletion"] == true || s["deleted"].is_null());
        for f in input["Filters"].as_array().into_iter().flatten() {
            let key = f["Key"].as_str().unwrap_or("");
            if !matches!(key, "name" | "description" | "tag-key" | "tag-value" | "all") {
                return Err(AwsError::not_implemented(format!("Filtering secrets by {key}")));
            }
            all.retain(|s| {
                let tags = |k: &str| s["tags"].as_array().into_iter().flatten().filter_map(|t| t[k].as_str().map(String::from)).collect::<Vec<_>>();
                let one = |k: &str| s[k].as_str().map(String::from).into_iter().collect::<Vec<_>>();
                let texts = match key { "name" => one("name"), "description" => one("description"), "tag-key" => tags("Key"), "tag-value" => tags("Value"), _ => [one("name"), one("description"), tags("Key"), tags("Value")].concat() };
                let hit = |want: &str| texts.iter().any(|t| if key == "name" || key.starts_with("tag") { t.starts_with(want) } else { t.to_lowercase().contains(&want.to_lowercase()) });
                let mut any = false;
                for v in f["Values"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    match v.strip_prefix('!') {
                        Some(not) if hit(not) => return false,
                        Some(_) => any = true,
                        None => any |= hit(v),
                    }
                }
                any
            });
        }
        all.sort_by_key(|s| s["created"].as_i64());
        if input["SortOrder"] != "asc" {
            all.reverse();
        }
        Ok(all)
    }
}

fn start(input: &Value) -> Result<usize> {
    input["NextToken"].as_str().map_or(Ok(0), |t| t.parse().map_err(|_| error("InvalidNextTokenException", "The NextToken value is invalid.")))
}

/// Moves a label to a version. The version that was current becomes the previous one.
fn place(s: &mut Value, stage: &str, to: Option<&str>) {
    let mut was = None;
    for (id, v) in s["versions"].as_object_mut().into_iter().flatten() {
        let stages = v["stages"].as_array_mut().unwrap();
        let had = stages.len();
        stages.retain(|x| x != stage);
        if stages.len() < had {
            was = Some(id.clone());
        }
        if to == Some(id) {
            stages.push(json!(stage));
        }
    }
    if let Some(old) = was.filter(|w| stage == "AWSCURRENT" && Some(w.as_str()) != to) {
        place(s, "AWSPREVIOUS", Some(&old));
    }
}

fn password(input: &Value) -> Result<Value> {
    let n = input["PasswordLength"].as_u64().unwrap_or(32) as usize;
    if !(1..=4096).contains(&n) {
        return Err(invalid("PasswordLength must be between 1 and 4096"));
    }
    let out = input["ExcludeCharacters"].as_str().unwrap_or("");
    let mut sets: Vec<Vec<char>> = [("ExcludeLowercase", "abcdefghijklmnopqrstuvwxyz"), ("ExcludeUppercase", "ABCDEFGHIJKLMNOPQRSTUVWXYZ"), ("ExcludeNumbers", "0123456789"), ("ExcludePunctuation", "!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~")]
        .iter().filter(|(k, _)| input[*k] != true).map(|(_, set)| set.chars().filter(|c| !out.contains(*c)).collect()).collect();
    if input["IncludeSpace"] == true {
        sets.push(vec![' ']);
    }
    sets.retain(|s| !s.is_empty());
    let all = sets.concat();
    if all.is_empty() {
        return Err(invalid("Every character has been excluded"));
    }
    let each = input["RequireEachIncludedType"].as_bool().unwrap_or(true);
    if each && n < sets.len() {
        return Err(invalid("PasswordLength is too short to hold every character type"));
    }
    loop {
        let p = pick(&all, n)?;
        // Trying again keeps every allowed password equally likely; very short ones take a few tries.
        if !each || sets.iter().all(|s| p.contains(s.as_slice())) {
            return Ok(json!({"RandomPassword": p}));
        }
    }
}
