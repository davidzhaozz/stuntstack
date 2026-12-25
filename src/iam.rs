//! IAM. Users, roles and policies are kept and linked as on AWS, but permissions are not enforced.
use crate::{Scope, error::{AwsError, Result}, kv::Kv, query, secrets::pick, sts, util::{iso, now_ms}};
use axum::{body::Body, http::{Request, Response}};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const KIND: &str = "iam";
const NS: &str = "https://iam.amazonaws.com/doc/2010-05-08/";

pub struct Iam {
    kv: Arc<Kv>,
    lock: Mutex<()>,
}

fn error(code: &'static str, m: impl Into<String>) -> AwsError {
    let status = match code { "NoSuchEntity" => 404, "EntityAlreadyExists" | "DeleteConflict" | "LimitExceeded" => 409, _ => 400 };
    AwsError::new(status, code, m)
}
fn bad(m: impl Into<String>) -> AwsError {
    error("ValidationError", m)
}
fn need<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().filter(|s| !s.is_empty()).ok_or_else(|| bad(format!("1 validation error detected: Value null at '{}{}' failed to satisfy constraint: Member must not be null", k[..1].to_lowercase(), &k[1..])))
}
fn random_id(prefix: &str) -> Result<String> {
    let letters: Vec<char> = ('A'..='Z').chain('2'..='7').collect();
    Ok(format!("{prefix}{}", pick(&letters, 17)?))
}
const PLAIN: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');
/// Policy documents travel URL-encoded inside the XML.
fn encoded(doc: &Value) -> Value {
    json!(percent_encoding::utf8_percent_encode(doc.as_str().unwrap_or(""), PLAIN).to_string())
}

fn document(text: &str, trust: bool) -> Result<()> {
    let wrong = |m: &str| error("MalformedPolicyDocument", m);
    let d: Value = serde_json::from_str(text).map_err(|_| wrong("This policy contains invalid Json"))?;
    let statements = match &d["Statement"] {
        Value::Array(a) => a.clone(),
        Value::Object(_) => vec![d["Statement"].clone()],
        _ => return Err(wrong("Syntax errors in policy.")),
    };
    for s in statements {
        if !matches!(s["Effect"].as_str(), Some("Allow" | "Deny")) || s["Action"].is_null() && s["NotAction"].is_null() {
            return Err(wrong("Syntax errors in policy."));
        }
        if trust && s["Principal"].is_null() && s["NotPrincipal"].is_null() {
            return Err(wrong("AssumeRolepolicy must contain Principal"));
        }
        if !trust && !s["Principal"].is_null() {
            return Err(wrong("Policy document should not specify a principal."));
        }
        if !trust && s["Resource"].is_null() && s["NotResource"].is_null() {
            return Err(wrong("Policy statement must contain resources."));
        }
    }
    Ok(())
}

/// The kinds of thing that have a name: what each is called, and how its IDs start.
const NAMED: [(&str, &str, &str); 5] = [("User", "user", "AIDA"), ("Role", "role", "AROA"), ("Group", "group", "AGPA"), ("Policy", "policy", "ANPA"), ("InstanceProfile", "instance-profile", "AIPA")];

impl Iam {
    pub fn new(kv: Arc<Kv>) -> Arc<Iam> {
        Arc::new(Iam { kv, lock: Mutex::default() })
    }

    pub async fn handle(&self, req: Request<Body>, scope: &Scope, request_id: &str) -> Response<Body> {
        let r = match query::read(req).await {
            Ok((action, input)) => self.call(&action, &input, scope).map(|v| query::reply(&action, NS, request_id, &v)),
            Err(e) => Err(e),
        };
        r.unwrap_or_else(|e| e.query_response(request_id))
    }

    fn id(scope: &Scope, noun: &str, name: &str) -> String {
        // Names are unique whatever their letter case.
        format!("{}/{noun}/{}", scope.account(), name.to_lowercase())
    }
    fn find(&self, noun: &str, name: &str, scope: &Scope) -> Result<Value> {
        self.kv.get(KIND, &Self::id(scope, noun, name))?.ok_or_else(|| error("NoSuchEntity", match noun {
            "Policy" => format!("Policy {name} does not exist or is not attachable."),
            "InstanceProfile" => format!("Instance Profile {name} cannot be found."),
            _ => format!("The {} with name {name} cannot be found.", noun.to_lowercase()),
        }))
    }
    fn save(&self, noun: &str, v: &Value, scope: &Scope) -> Result<()> {
        self.kv.put(KIND, &Self::id(scope, noun, v["name"].as_str().unwrap_or("")), v)
    }
    fn all(&self, noun: &str, scope: &Scope) -> Result<Vec<Value>> {
        Ok(self.kv.list(KIND)?.into_iter().filter(|v| v["noun"] == noun && v["account"] == scope.account()).collect())
    }
    /// Policies are named by ARN. Those that AWS provides exist for everyone.
    fn policy(&self, arn: &str, scope: &Scope) -> Result<Value> {
        let name = arn.rsplit('/').next().unwrap_or("");
        if arn.starts_with("arn:aws:iam::aws:policy/") && !name.is_empty() {
            return Ok(json!({"name": name, "arn": arn, "id": "ANPAAWSMANAGEDPOLICY0", "path": arn.trim_start_matches("arn:aws:iam::aws:policy").trim_end_matches(name), "created": 1_420_070_400_000i64, "changed": 1_420_070_400_000i64, "aws": true, "default": "v1", "tags": []}));
        }
        self.find("Policy", name, scope).ok().filter(|p| p["arn"] == arn).ok_or_else(|| error("NoSuchEntity", format!("Policy {arn} does not exist or is not attachable.")))
    }
    fn holders(&self, arn: &str, scope: &Scope) -> Result<Vec<Value>> {
        Ok(self.kv.list(KIND)?.into_iter().filter(|v| v["account"] == scope.account() && v["attached"].as_array().is_some_and(|a| a.iter().any(|x| x == arn))).collect())
    }

    pub fn create(&self, noun: &str, input: &Value, scope: &Scope) -> Result<Value> {
        let (_, part, prefix) = NAMED.iter().find(|n| n.0 == noun).unwrap();
        let name = need(input, &format!("{noun}Name"))?;
        let longest = if noun == "Policy" || noun == "InstanceProfile" || noun == "Group" { 128 } else { 64 };
        if name.len() > longest || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"+=,.@_-".contains(&b)) {
            return Err(bad(format!("The specified value for {}Name is invalid. It must contain only alphanumeric characters and/or the following: +=,.@_-", part)));
        }
        if self.kv.get(KIND, &Self::id(scope, noun, name))?.is_some() {
            return Err(error("EntityAlreadyExists", match noun {
                "Policy" => format!("A policy called {name} already exists. Duplicate names are not allowed."),
                "InstanceProfile" => format!("Instance Profile {name} already exists."),
                _ => format!("{noun} with name {name} already exists."),
            }));
        }
        let path = input["Path"].as_str().unwrap_or("/");
        if !path.starts_with('/') || !path.ends_with('/') {
            return Err(bad("The specified value for path is invalid. It must begin and end with / and contain only alphanumeric characters and/or / characters."));
        }
        let now = now_ms();
        let mut v = json!({"noun": noun, "account": scope.account(), "name": name, "path": path, "id": random_id(prefix)?, "arn": format!("arn:aws:iam::{}:{part}{path}{name}", scope.account()), "created": now, "tags": input["Tags"].as_array().cloned().unwrap_or_default(), "attached": [], "inline": {}, "boundary": input["PermissionsBoundary"]});
        match noun {
            "Role" => {
                let doc = need(input, "AssumeRolePolicyDocument")?;
                document(doc, true)?;
                v["trust"] = json!(doc);
                v["description"] = input["Description"].clone();
                v["max"] = json!(session_length(input)?.unwrap_or(3600));
            }
            "Policy" => {
                let doc = need(input, "PolicyDocument")?;
                document(doc, false)?;
                v["description"] = input["Description"].clone();
                v["changed"] = json!(now);
                v["default"] = json!("v1");
                v["next"] = json!(2);
                v["versions"] = json!([{"id": "v1", "doc": doc, "created": now}]);
            }
            "User" => v["groups"] = json!([]),
            "InstanceProfile" => v["roles"] = json!([]),
            _ => {}
        }
        self.save(noun, &v, scope)?;
        Ok(v)
    }

    fn show(&self, noun: &str, v: &Value, scope: &Scope) -> Result<Value> {
        let mut out = json!({"Path": v["path"], format!("{noun}Name"): v["name"], format!("{noun}Id"): v["id"], "Arn": v["arn"], "CreateDate": iso(v["created"].as_i64().unwrap_or(0))});
        if !v["boundary"].is_null() {
            out["PermissionsBoundary"] = json!({"PermissionsBoundaryType": "Policy", "PermissionsBoundaryArn": v["boundary"]});
        }
        if noun != "Group" && v["tags"].as_array().is_some_and(|t| !t.is_empty()) {
            out["Tags"] = v["tags"].clone();
        }
        match noun {
            "Role" => {
                out["AssumeRolePolicyDocument"] = encoded(&v["trust"]);
                out["Description"] = v["description"].clone();
                out["MaxSessionDuration"] = v["max"].clone();
            }
            "Policy" => {
                out["DefaultVersionId"] = v["default"].clone();
                out["AttachmentCount"] = json!(self.holders(v["arn"].as_str().unwrap_or(""), scope)?.len());
                out["PermissionsBoundaryUsageCount"] = json!(0);
                out["IsAttachable"] = json!(true);
                out["Description"] = v["description"].clone();
                out["UpdateDate"] = json!(iso(v["changed"].as_i64().unwrap_or(0)));
            }
            "InstanceProfile" => {
                let roles: Vec<Value> = v["roles"].as_array().into_iter().flatten().filter_map(|r| self.find("Role", r.as_str()?, scope).ok()).map(|r| self.show("Role", &r, scope)).collect::<Result<_>>()?;
                out["Roles"] = json!(roles);
            }
            _ => {}
        }
        Ok(out)
    }

    fn remove(&self, noun: &str, name: &str, scope: &Scope) -> Result<()> {
        let v = self.find(noun, name, scope)?;
        let conflict = |m: &str| Err(error("DeleteConflict", m));
        if v["attached"].as_array().is_some_and(|a| !a.is_empty()) {
            return conflict("Cannot delete entity, must detach all policies first.");
        }
        if v["inline"].as_object().is_some_and(|a| !a.is_empty()) {
            return conflict("Cannot delete entity, must delete policies first.");
        }
        match noun {
            "User" if v["groups"].as_array().is_some_and(|g| !g.is_empty()) => return conflict("Cannot delete entity, must remove users from group first."),
            "User" if !self.keys(name, scope)?.is_empty() => return conflict("Cannot delete entity, must delete access keys first."),
            "Group" if self.all("User", scope)?.iter().any(|u| u["groups"].as_array().is_some_and(|g| g.contains(&v["name"]))) => return conflict("Cannot delete entity, must remove users from group first."),
            "Role" if self.all("InstanceProfile", scope)?.iter().any(|p| p["roles"].as_array().is_some_and(|r| r.contains(&v["name"]))) => return conflict("Cannot delete entity, must remove roles from instance profile first."),
            "InstanceProfile" if v["roles"].as_array().is_some_and(|r| !r.is_empty()) => return conflict("Cannot delete entity, must remove roles from instance profile first."),
            _ => {}
        }
        self.kv.delete(KIND, &Self::id(scope, noun, name))
    }

    fn keys(&self, user: &str, scope: &Scope) -> Result<Vec<Value>> {
        Ok(self.all("AccessKey", scope)?.into_iter().filter(|k| k["user"].as_str().is_some_and(|u| u.eq_ignore_ascii_case(user))).collect())
    }

    /// The user a request is about; without a name, the one whose key signed it.
    fn user_name(&self, input: &Value, scope: &Scope) -> Result<String> {
        if let Some(n) = input["UserName"].as_str() {
            return Ok(n.into());
        }
        let key = self.kv.get(KIND, &Self::id(scope, "AccessKey", &scope.access_key))?;
        key.and_then(|k| k["user"].as_str().map(String::from)).ok_or_else(|| bad("Must specify userName when calling with non-User credentials"))
    }

    fn call(&self, action: &str, input: &Value, scope: &Scope) -> Result<Value> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let done = || Ok(json!({}));
        // CreateUser, GetRole, ListGroups and so on.
        for (noun, _, _) in NAMED {
            let many = if noun == "Policy" { "Policies".to_string() } else { format!("{noun}s") };
            let field = format!("{noun}Name");
            if action == format!("Create{noun}") {
                return Ok(json!({noun: self.show(noun, &self.create(noun, input, scope)?, scope)?}));
            }
            if action == format!("List{many}") {
                let prefix = input["PathPrefix"].as_str().unwrap_or("/");
                let mut all = vec![];
                if !(noun == "Policy" && input["Scope"] == "AWS") {
                    for v in self.all(noun, scope)?.iter().filter(|v| v["path"].as_str().is_some_and(|p| p.starts_with(prefix))) {
                        let mut s = self.show(noun, v, scope)?;
                        if input["OnlyAttached"] == "true" && s["AttachmentCount"] == 0 {
                            continue;
                        }
                        // As on AWS, lists leave out tags.
                        s.as_object_mut().unwrap().shift_remove("Tags");
                        all.push(s);
                    }
                }
                return page(&many, all, input);
            }
            let whose = |input: &Value| -> Result<Value> {
                match noun {
                    "Policy" => self.policy(need(input, "PolicyArn")?, scope),
                    "User" => self.find(noun, &self.user_name(input, scope)?, scope),
                    _ => self.find(noun, need(input, &field)?, scope),
                }
            };
            if action == format!("Get{noun}") {
                if noun == "User" && input["UserName"].is_null() && self.user_name(input, scope).is_err() {
                    let account = scope.account();
                    return Ok(json!({"User": {"Path": "/", "UserId": account, "Arn": format!("arn:aws:iam::{account}:root"), "CreateDate": iso(0)}}));
                }
                let v = whose(input)?;
                let mut out = json!({noun: self.show(noun, &v, scope)?});
                if noun == "Group" {
                    let users: Vec<Value> = self.all("User", scope)?.iter().filter(|u| u["groups"].as_array().is_some_and(|g| g.contains(&v["name"]))).map(|u| self.show("User", u, scope)).collect::<Result<_>>()?;
                    out["Users"] = json!(users);
                    out["IsTruncated"] = json!(false);
                }
                return Ok(out);
            }
            if action == format!("Delete{noun}") {
                if noun == "Policy" {
                    let p = whose(input)?;
                    let arn = p["arn"].as_str().unwrap_or("");
                    if p["aws"] == true {
                        return Err(error("AccessDenied", "Policies provided by AWS cannot be deleted"));
                    }
                    if !self.holders(arn, scope)?.is_empty() {
                        return Err(error("DeleteConflict", "Cannot delete a policy attached to entities."));
                    }
                    if p["versions"].as_array().is_some_and(|v| v.len() > 1) {
                        return Err(error("DeleteConflict", "This policy has more than one version. Before you delete a policy, you must delete the policy's versions. The default version is deleted with the policy."));
                    }
                    self.kv.delete(KIND, &Self::id(scope, noun, p["name"].as_str().unwrap_or("")))?;
                    return done();
                }
                self.remove(noun, need(input, &field)?, scope)?;
                return done();
            }
            if noun != "Group" && (action == format!("Tag{noun}") || action == format!("Untag{noun}") || action == format!("List{noun}Tags")) {
                let mut v = whose(input)?;
                if action.starts_with("List") {
                    return page("Tags", v["tags"].as_array().cloned().unwrap_or_default(), input);
                }
                let new = input["Tags"].as_array().cloned().unwrap_or_default();
                let tags = v["tags"].as_array_mut().unwrap();
                tags.retain(|t| !new.iter().any(|n| n["Key"] == t["Key"]) && !input["TagKeys"].as_array().is_some_and(|k| k.contains(&t["Key"])));
                tags.extend(new);
                self.save(noun, &v, scope)?;
                return done();
            }
            if !matches!(noun, "User" | "Role" | "Group") {
                continue;
            }
            if action == format!("Attach{noun}Policy") || action == format!("Detach{noun}Policy") {
                let mut v = self.find(noun, need(input, &field)?, scope)?;
                let arn = need(input, "PolicyArn")?;
                let attached = v["attached"].as_array_mut().unwrap();
                let at = attached.iter().position(|a| a == arn);
                if action.starts_with('A') {
                    self.policy(arn, scope)?;
                    if at.is_none() {
                        attached.push(json!(arn));
                    }
                } else {
                    attached.remove(at.ok_or_else(|| error("NoSuchEntity", format!("Policy {arn} was not found.")))?);
                }
                self.save(noun, &v, scope)?;
                return done();
            }
            if action == format!("ListAttached{noun}Policies") {
                let v = self.find(noun, need(input, &field)?, scope)?;
                let all = v["attached"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|a| json!({"PolicyName": a.rsplit('/').next(), "PolicyArn": a})).collect();
                return page("AttachedPolicies", all, input);
            }
            if action == format!("List{noun}Policies") {
                let v = self.find(noun, need(input, &field)?, scope)?;
                return page("PolicyNames", v["inline"].as_object().into_iter().flatten().map(|(k, _)| json!(k)).collect(), input);
            }
            if action == format!("Put{noun}Policy") || action == format!("Get{noun}Policy") || action == format!("Delete{noun}Policy") {
                let mut v = self.find(noun, need(input, &field)?, scope)?;
                let policy = need(input, "PolicyName")?;
                if action.starts_with('P') {
                    let doc = need(input, "PolicyDocument")?;
                    document(doc, false)?;
                    v["inline"][policy] = json!(doc);
                } else {
                    let doc = v["inline"].as_object_mut().unwrap().shift_remove(policy).ok_or_else(|| error("NoSuchEntity", format!("The {} policy with name {policy} cannot be found.", noun.to_lowercase())))?;
                    if action.starts_with('G') {
                        return Ok(json!({field: v["name"], "PolicyName": policy, "PolicyDocument": encoded(&doc)}));
                    }
                }
                self.save(noun, &v, scope)?;
                return done();
            }
            if noun != "Group" && (action == format!("Put{noun}PermissionsBoundary") || action == format!("Delete{noun}PermissionsBoundary")) {
                let mut v = self.find(noun, need(input, &field)?, scope)?;
                v["boundary"] = input["PermissionsBoundary"].clone();
                self.save(noun, &v, scope)?;
                return done();
            }
        }
        match action {
            "UpdateAssumeRolePolicy" => {
                let mut r = self.find("Role", need(input, "RoleName")?, scope)?;
                let doc = need(input, "PolicyDocument")?;
                document(doc, true)?;
                r["trust"] = json!(doc);
                self.save("Role", &r, scope)?;
                done()
            }
            "UpdateRole" => {
                let mut r = self.find("Role", need(input, "RoleName")?, scope)?;
                if !input["Description"].is_null() {
                    r["description"] = input["Description"].clone();
                }
                if let Some(n) = session_length(input)? {
                    r["max"] = json!(n);
                }
                self.save("Role", &r, scope)?;
                done()
            }
            "CreateServiceLinkedRole" => {
                let service = need(input, "AWSServiceName")?;
                let words: String = service.split('.').next().unwrap_or("").split('-').map(|w| w[..1.min(w.len())].to_uppercase() + &w[1.min(w.len())..]).collect();
                let trust = json!({"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Principal": {"Service": [service]}, "Action": ["sts:AssumeRole"]}]}).to_string();
                let r = self.create("Role", &json!({"RoleName": format!("AWSServiceRoleFor{words}"), "Path": format!("/aws-service-role/{service}/"), "AssumeRolePolicyDocument": trust}), scope)
                    .map_err(|e| if e.code == "EntityAlreadyExists" { error("InvalidInput", "Service role name AWSServiceRoleFor has been taken in this account, please try a different suffix.") } else { e })?;
                Ok(json!({"Role": self.show("Role", &r, scope)?}))
            }
            "CreatePolicyVersion" | "ListPolicyVersions" | "GetPolicyVersion" | "SetDefaultPolicyVersion" | "DeletePolicyVersion" => {
                let mut p = self.policy(need(input, "PolicyArn")?, scope)?;
                if p["aws"] == true {
                    return Err(AwsError::not_implemented("The text of policies provided by AWS"));
                }
                let show = |p: &Value, v: &Value, doc: bool| {
                    let mut o = json!({"VersionId": v["id"], "IsDefaultVersion": v["id"] == p["default"], "CreateDate": iso(v["created"].as_i64().unwrap_or(0))});
                    if doc {
                        o["Document"] = encoded(&v["doc"]);
                    }
                    o
                };
                if action == "ListPolicyVersions" {
                    return page("Versions", p["versions"].as_array().into_iter().flatten().rev().map(|v| show(&p, v, false)).collect(), input);
                }
                if action == "CreatePolicyVersion" {
                    let doc = need(input, "PolicyDocument")?;
                    document(doc, false)?;
                    if p["versions"].as_array().unwrap().len() >= 5 {
                        return Err(error("LimitExceeded", "A managed policy can have up to 5 versions. Before you create a new version, you must delete an existing version."));
                    }
                    let n = p["next"].as_i64().unwrap_or(2);
                    let v = json!({"id": format!("v{n}"), "doc": doc, "created": now_ms()});
                    p["next"] = json!(n + 1);
                    p["versions"].as_array_mut().unwrap().push(v.clone());
                    if input["SetAsDefault"] == "true" {
                        p["default"] = v["id"].clone();
                    }
                    p["changed"] = json!(now_ms());
                    self.save("Policy", &p, scope)?;
                    return Ok(json!({"PolicyVersion": show(&p, &v, false)}));
                }
                let id = need(input, "VersionId")?;
                let at = p["versions"].as_array().unwrap().iter().position(|v| v["id"] == id).ok_or_else(|| error("NoSuchEntity", format!("Policy version {id} does not exist or is not attachable.")))?;
                match action {
                    "GetPolicyVersion" => return Ok(json!({"PolicyVersion": show(&p, &p["versions"][at], true)})),
                    "SetDefaultPolicyVersion" => p["default"] = json!(id),
                    _ if p["default"] == id => return Err(error("DeleteConflict", "Cannot delete the default version of a policy.")),
                    _ => drop(p["versions"].as_array_mut().unwrap().remove(at)),
                }
                p["changed"] = json!(now_ms());
                self.save("Policy", &p, scope)?;
                done()
            }
            "ListEntitiesForPolicy" => {
                let arn = need(input, "PolicyArn")?;
                self.policy(arn, scope)?;
                let holders = self.holders(arn, scope)?;
                let of = |noun: &str| holders.iter().filter(|h| h["noun"] == noun).map(|h| json!({format!("{noun}Name"): h["name"], format!("{noun}Id"): h["id"]})).collect::<Vec<_>>();
                Ok(json!({"PolicyGroups": of("Group"), "PolicyUsers": of("User"), "PolicyRoles": of("Role"), "IsTruncated": false}))
            }
            "AddUserToGroup" | "RemoveUserFromGroup" => {
                let group = self.find("Group", need(input, "GroupName")?, scope)?;
                let mut u = self.find("User", need(input, "UserName")?, scope)?;
                let groups = u["groups"].as_array_mut().unwrap();
                groups.retain(|g| *g != group["name"]);
                if action.starts_with('A') {
                    groups.push(group["name"].clone());
                }
                self.save("User", &u, scope)?;
                done()
            }
            "ListGroupsForUser" => {
                let u = self.find("User", need(input, "UserName")?, scope)?;
                let all = u["groups"].as_array().into_iter().flatten().filter_map(|g| self.find("Group", g.as_str()?, scope).ok()).map(|g| self.show("Group", &g, scope)).collect::<Result<_>>()?;
                page("Groups", all, input)
            }
            "AddRoleToInstanceProfile" | "RemoveRoleFromInstanceProfile" => {
                let role = self.find("Role", need(input, "RoleName")?, scope)?;
                let mut p = self.find("InstanceProfile", need(input, "InstanceProfileName")?, scope)?;
                let roles = p["roles"].as_array_mut().unwrap();
                if action.starts_with('A') {
                    if !roles.is_empty() {
                        return Err(error("LimitExceeded", "Cannot exceed quota for InstanceSessionsPerInstanceProfile: 1"));
                    }
                    roles.push(role["name"].clone());
                } else {
                    roles.retain(|r| *r != role["name"]);
                }
                self.save("InstanceProfile", &p, scope)?;
                done()
            }
            "ListInstanceProfilesForRole" => {
                let role = self.find("Role", need(input, "RoleName")?, scope)?;
                let all = self.all("InstanceProfile", scope)?.iter().filter(|p| p["roles"].as_array().is_some_and(|r| r.contains(&role["name"]))).map(|p| self.show("InstanceProfile", p, scope)).collect::<Result<_>>()?;
                page("InstanceProfiles", all, input)
            }
            "CreateAccessKey" => {
                let user = self.find("User", &self.user_name(input, scope)?, scope)?;
                let name = user["name"].as_str().unwrap_or("");
                if self.keys(name, scope)?.len() >= 2 {
                    return Err(error("LimitExceeded", "Cannot exceed quota for AccessKeysPerUser: 2"));
                }
                let (id, secret) = sts::new_key("AKIA", scope.account())?;
                let k = json!({"noun": "AccessKey", "account": scope.account(), "name": id, "user": name, "status": "Active", "created": now_ms()});
                self.save("AccessKey", &k, scope)?;
                Ok(json!({"AccessKey": {"UserName": name, "AccessKeyId": id, "Status": "Active", "SecretAccessKey": secret, "CreateDate": iso(now_ms())}}))
            }
            "ListAccessKeys" => {
                let user = self.find("User", &self.user_name(input, scope)?, scope)?;
                let all = self.keys(user["name"].as_str().unwrap_or(""), scope)?.iter().map(|k| json!({"UserName": k["user"], "AccessKeyId": k["name"], "Status": k["status"], "CreateDate": iso(k["created"].as_i64().unwrap_or(0))})).collect();
                page("AccessKeyMetadata", all, input)
            }
            "DeleteAccessKey" | "UpdateAccessKey" => {
                let id = need(input, "AccessKeyId")?;
                let mut k = self.find("AccessKey", id, scope).map_err(|_| error("NoSuchEntity", format!("The Access Key with id {id} cannot be found.")))?;
                if action.starts_with('D') {
                    self.kv.delete(KIND, &Self::id(scope, "AccessKey", id))?;
                } else {
                    k["status"] = json!(need(input, "Status")?);
                    self.save("AccessKey", &k, scope)?;
                }
                done()
            }
            "ListAccountAliases" => page("AccountAliases", vec![], input),
            _ => Err(AwsError::not_implemented(format!("iam:{action}"))),
        }
    }

    /// A role by ARN, for services that act as one.
    pub fn role(&self, arn: &str) -> Result<Option<Value>> {
        let (Some(account), Some(name)) = (arn.split(':').nth(4), arn.rsplit('/').next()) else { return Ok(None) };
        Ok(self.kv.get(KIND, &format!("{account}/Role/{}", name.to_lowercase()))?.filter(|r| r["arn"] == arn))
    }
    /// The user who owns an access key.
    pub fn owner(&self, scope: &Scope) -> Result<Option<Value>> {
        let Some(k) = self.kv.get(KIND, &Self::id(scope, "AccessKey", &scope.access_key))? else { return Ok(None) };
        self.kv.get(KIND, &Self::id(scope, "User", k["user"].as_str().unwrap_or("")))
    }
}

fn session_length(input: &Value) -> Result<Option<i64>> {
    let Some(n) = input["MaxSessionDuration"].as_str() else { return Ok(None) };
    n.parse::<i64>().ok().filter(|n| (3600..=43200).contains(n)).map(Some).ok_or_else(|| bad("MaxSessionDuration must be between 3600 and 43200 seconds"))
}

fn page(name: &str, all: Vec<Value>, input: &Value) -> Result<Value> {
    let number = |k: &str, or: usize| input[k].as_str().map_or(Ok(or), |s| s.parse::<usize>().map_err(|_| bad(format!("{k} is not valid"))));
    let (from, limit) = (number("Marker", 0)?, number("MaxItems", 100)?.clamp(1, 1000));
    let more = all.len() > from + limit;
    let mut out = json!({"IsTruncated": more});
    out[name] = all.into_iter().skip(from).take(limit).collect();
    if more {
        out["Marker"] = json!((from + limit).to_string());
    }
    Ok(out)
}
