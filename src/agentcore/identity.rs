//! AgentCore Identity: who an agent is, and the keys and tokens it may use for other services.
use super::{invalid, missing, more, reply};
use crate::{Scope, error::{AwsError, Result, err}, jwt, kv::Kv, secrets::Secrets, util::{now_ms, reach, url_encode}};
use axum::{body::Body, http::Response};
use base64::{Engine, prelude::{BASE64_STANDARD as B64, BASE64_URL_SAFE_NO_PAD as B64URL}};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::{Arc, Mutex, MutexGuard}, time::Duration};

const WORKLOAD: &str = "agentcore-workload";
const API_KEY: &str = "agentcore-apikey";
const OAUTH: &str = "agentcore-oauth2";
const TOKEN: &str = "agentcore-token";
/// A sign-in must be finished within ten minutes, as on AWS.
const SIGN_IN: i64 = 600_000;

pub struct Identity {
    kv: Arc<Kv>,
    secrets: Arc<Secrets>,
    http: reqwest::Client,
    in_container: bool,
    /// The address browsers use for this emulator.
    base: String,
    sessions: Mutex<HashMap<String, Value>>,
}

fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
fn seconds() -> Value {
    json!(now_ms() as f64 / 1000.0)
}
fn public(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() { o.retain(|k, v| !k.starts_with(char::is_uppercase) && !v.is_null()) }
    v
}
fn only(v: &Value, keys: &[&str]) -> Value {
    keys.iter().filter(|k| !v[**k].is_null()).map(|k| (k.to_string(), v[*k].clone())).collect::<serde_json::Map<_, _>>().into()
}
fn name_of(v: &Value) -> Result<&str> {
    v["name"].as_str().filter(|n| !n.is_empty() && n.len() <= 128 && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))).ok_or_else(|| invalid("name must hold up to 128 letters, numbers, hyphens and underscores"))
}
fn random() -> String {
    B64URL.encode([*uuid::Uuid::new_v4().as_bytes(), *uuid::Uuid::new_v4().as_bytes()].concat())
}
/// Names the person a token was issued to.
fn person(token: &str) -> std::result::Result<String, String> {
    let c = jwt::claims(token)?;
    Ok(format!("jwt:{}|{}", text(&c, "iss"), c["sub"].as_str().ok_or("it names no subject")?))
}

/// Where the well-known vendors sign people in: authorization, then token.
fn vendor(name: &str, tenant: &str) -> Option<(String, String)> {
    let (a, t) = match name {
        "GoogleOauth2" => ("https://accounts.google.com/o/oauth2/v2/auth", "https://oauth2.googleapis.com/token"),
        "GithubOauth2" => ("https://github.com/login/oauth/authorize", "https://github.com/login/oauth/access_token"),
        "SlackOauth2" => ("https://slack.com/openid/connect/authorize", "https://slack.com/api/openid.connect.token"),
        "SalesforceOauth2" => ("https://login.salesforce.com/services/oauth2/authorize", "https://login.salesforce.com/services/oauth2/token"),
        "MicrosoftOauth2" => { let t = format!("https://login.microsoftonline.com/{}/oauth2/v2.0", if tenant.is_empty() { "common" } else { tenant }); return Some((format!("{t}/authorize"), format!("{t}/token"))) }
        "AtlassianOauth2" => ("https://auth.atlassian.com/authorize", "https://auth.atlassian.com/oauth/token"),
        "LinkedinOauth2" => ("https://www.linkedin.com/oauth/v2/authorization", "https://www.linkedin.com/oauth/v2/accessToken"),
        _ => return None,
    };
    Some((a.into(), t.into()))
}

impl Identity {
    pub fn new(kv: Arc<Kv>, secrets: Arc<Secrets>, in_container: bool, base: &str) -> Arc<Identity> {
        let http = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(20)).build().expect("HTTP client");
        Arc::new(Identity { kv, secrets, http, in_container, base: base.trim_end_matches('/').into(), sessions: Mutex::default() })
    }
    fn sessions(&self) -> MutexGuard<'_, HashMap<String, Value>> {
        let mut s = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        s.retain(|_, v| now_ms() - v["At"].as_i64().unwrap_or(0) < SIGN_IN);
        s
    }

    /// A workload by name. Runtimes and gateways each have one of their own, named by their ID.
    fn workload(&self, name: &str, scope: &Scope) -> Result<Value> {
        if let Some(w) = self.kv.get(WORKLOAD, name)? { return Ok(w) }
        self.automatic(scope)?.into_iter().find(|w| w["name"] == name).ok_or_else(|| missing(&format!("Workload identity {name}")))
    }
    fn automatic(&self, scope: &Scope) -> Result<Vec<Value>> {
        let mut out = vec![];
        for (kind, id, made) in [(super::KIND, "id", "createdAt"), (super::gateway::GATEWAY, "gatewayId", "createdAt")] {
            for r in self.kv.list(kind)? {
                let at = r[made].as_str().and_then(crate::jsonata::read_iso).map_or(seconds(), |ms| json!(ms as f64 / 1000.0));
                out.push(json!({"name": r[id], "workloadIdentityArn": workload_arn(scope, text(&r, id)), "allowedResourceOauth2ReturnUrls": [], "createdTime": at, "lastUpdatedTime": at}));
            }
        }
        Ok(out)
    }

    /// Makes a workload access token: for the agent itself, or for a person it works for.
    pub fn token_for(&self, workload: &str, user: Option<&str>, user_token: Option<&str>) -> String {
        let v = json!({"workload": workload, "user": user, "userToken": user_token, "exp": now_ms() + 3_600_000});
        format!("local-workload-token.{}", B64URL.encode(v.to_string()))
    }
    fn open(&self, input: &Value) -> Result<Value> {
        let v: Option<Value> = text(input, "workloadIdentityToken").strip_prefix("local-workload-token.").and_then(|t| B64URL.decode(t).ok()).and_then(|b| serde_json::from_slice(&b).ok());
        v.filter(|v| v["exp"].as_i64() > Some(now_ms())).ok_or_else(|| AwsError::new(401, "UnauthorizedException", "The workload access token is not valid or has expired"))
    }

    fn secret(&self, p: &Value, field: &str, scope: &Scope) -> std::result::Result<String, String> {
        let v = self.secrets.call("GetSecretValue", &json!({"SecretId": p[field]["secretArn"]}), scope).map_err(|e| e.message)?;
        let s = text(&v, "SecretString");
        let key = p[if field == "apiKeySecretArn" { "apiKeySecretJsonKey" } else { "clientSecretJsonKey" }].as_str().unwrap_or("");
        serde_json::from_str::<Value>(s).ok().and_then(|j| j[key].as_str().map(String::from)).ok_or_else(|| format!("The secret has no text under the key {key}"))
    }
    /// Keeps a key in Secrets Manager, where AWS keeps it too, or points to one that is there.
    fn keep(&self, input: &Value, plain: &str, config: &str, source: &str, out: (&str, &str, &str), place: String, field: &str, old: Option<&Value>, scope: &Scope) -> Result<Value> {
        if input[source] == "EXTERNAL" || !input[config].is_null() {
            let c = &input[config];
            let s = self.secrets.call("DescribeSecret", &json!({"SecretId": c["secretId"]}), scope).map_err(|_| invalid(format!("The secret {} does not exist", text(c, "secretId"))))?;
            return Ok(json!({out.0: {"secretArn": s["ARN"]}, out.1: c["jsonKey"], out.2: "EXTERNAL"}));
        }
        let value = input[plain].as_str().filter(|s| !s.is_empty()).ok_or_else(|| invalid(format!("{plain} is required")))?;
        let body = json!({field: value}).to_string();
        if let Some(o) = old.filter(|o| o[out.2] == "MANAGED") {
            self.secrets.call("PutSecretValue", &json!({"SecretId": o[out.0]["secretArn"], "SecretString": body, "ClientRequestToken": uuid::Uuid::new_v4().to_string()}), scope)?;
            return Ok(only(o, &[out.0, out.1, out.2]));
        }
        let _ = self.secrets.call("DeleteSecret", &json!({"SecretId": place, "ForceDeleteWithoutRecovery": true}), scope);
        let s = self.secrets.call("CreateSecret", &json!({"Name": place, "SecretString": body, "ClientRequestToken": uuid::Uuid::new_v4().to_string()}), scope)?;
        Ok(json!({out.0: {"secretArn": s["ARN"]}, out.1: field, out.2: "MANAGED"}))
    }
    fn drop_secret(&self, p: &Value, arn: &str, source: &str, scope: &Scope) {
        if p[source] == "MANAGED" { let _ = self.secrets.call("DeleteSecret", &json!({"SecretId": p[arn]["secretArn"], "ForceDeleteWithoutRecovery": true}), scope); }
    }

    pub async fn route(&self, op: &str, input: Value, scope: &Scope) -> Result<Response<Body>> {
        let vault = format!("arn:aws:bedrock-agentcore:{}:{}:token-vault/default", scope.region, scope.account());
        const KEY: (&str, &str, &str) = ("apiKeySecretArn", "apiKeySecretJsonKey", "apiKeySecretSource");
        const CLIENT: (&str, &str, &str) = ("clientSecretArn", "clientSecretJsonKey", "clientSecretSource");
        let taken = |n: &str| AwsError::new(409, "ConflictException", format!("{n} already exists"));
        match op {
            "CreateWorkloadIdentity" => {
                let name = name_of(&input)?;
                if self.workload(name, scope).is_ok() { return Err(taken(name)) }
                let now = seconds();
                let w = json!({"name": name, "workloadIdentityArn": workload_arn(scope, name), "allowedResourceOauth2ReturnUrls": if input["allowedResourceOauth2ReturnUrls"].is_null() { json!([]) } else { input["allowedResourceOauth2ReturnUrls"].clone() }, "createdTime": now, "lastUpdatedTime": now});
                self.kv.put(WORKLOAD, name, &w)?;
                super::tag(&self.kv, text(&w, "workloadIdentityArn"), &input["tags"])?;
                Ok(reply(201, only(&w, &["name", "workloadIdentityArn", "allowedResourceOauth2ReturnUrls"])))
            }
            "GetWorkloadIdentity" => Ok(reply(200, self.workload(name_of(&input)?, scope)?)),
            "UpdateWorkloadIdentity" => {
                let mut w = self.workload(name_of(&input)?, scope)?;
                if !input["allowedResourceOauth2ReturnUrls"].is_null() { w["allowedResourceOauth2ReturnUrls"] = input["allowedResourceOauth2ReturnUrls"].clone() }
                w["lastUpdatedTime"] = seconds();
                self.kv.put(WORKLOAD, text(&w, "name"), &w)?;
                Ok(reply(200, w))
            }
            "DeleteWorkloadIdentity" => { let name = name_of(&input)?; let w = self.workload(name, scope)?; self.kv.delete(WORKLOAD, name)?; self.kv.delete(super::TAGS, text(&w, "workloadIdentityArn"))?; Ok(reply(204, json!({}))) }
            "ListWorkloadIdentities" => {
                let mut all = self.kv.list(WORKLOAD)?;
                for w in self.automatic(scope)? { if !all.iter().any(|x| x["name"] == w["name"]) { all.push(w) } }
                more("workloadIdentities", all.iter().map(|w| only(w, &["name", "workloadIdentityArn"])).collect(), &input, 20)
            }

            "CreateApiKeyCredentialProvider" | "UpdateApiKeyCredentialProvider" => {
                let name = name_of(&input)?;
                let old = self.kv.get(API_KEY, name)?;
                let new = op.starts_with("Create");
                if new && old.is_some() { return Err(taken(name)) }
                if !new && old.is_none() { return Err(missing(&format!("Credential provider {name}"))) }
                let mut p = self.keep(&input, "apiKey", "apiKeySecretConfig", "apiKeySecretSource", KEY, format!("bedrock-agentcore-identity!default/apikey/{name}"), "api_key_value", old.as_ref(), scope)?;
                (p["name"], p["credentialProviderArn"], p["createdTime"], p["lastUpdatedTime"]) = (json!(name), json!(format!("{vault}/apikeycredentialprovider/{name}")), old.map_or(seconds(), |o| o["createdTime"].clone()), seconds());
                self.kv.put(API_KEY, name, &p)?;
                if new { super::tag(&self.kv, text(&p, "credentialProviderArn"), &input["tags"])?; }
                Ok(reply(if new { 201 } else { 200 }, p))
            }
            "GetApiKeyCredentialProvider" => Ok(reply(200, self.provider(API_KEY, name_of(&input)?)?)),
            "DeleteApiKeyCredentialProvider" => {
                let name = name_of(&input)?;
                if let Some(p) = self.kv.get(API_KEY, name)? { self.kv.delete(super::TAGS, text(&p, "credentialProviderArn"))?; self.drop_secret(&p, KEY.0, KEY.2, scope); self.kv.delete(API_KEY, name)? }
                Ok(reply(204, json!({})))
            }
            "ListApiKeyCredentialProviders" => more("credentialProviders", self.kv.list(API_KEY)?.iter().map(|p| only(p, &["name", "credentialProviderArn", "createdTime", "lastUpdatedTime"])).collect(), &input, 20),

            "CreateOauth2CredentialProvider" | "UpdateOauth2CredentialProvider" => {
                let name = name_of(&input)?;
                let old = self.kv.get(OAUTH, name)?;
                let new = op.starts_with("Create");
                if new && old.is_some() { return Err(taken(name)) }
                if !new && old.is_none() { return Err(missing(&format!("Credential provider {name}"))) }
                let kind = input["credentialProviderVendor"].as_str().ok_or_else(|| invalid("credentialProviderVendor is required"))?;
                let (what, c) = input["oauth2ProviderConfigInput"].as_object().and_then(|o| o.iter().find(|(_, v)| v.is_object())).ok_or_else(|| invalid("oauth2ProviderConfigInput is required"))?;
                for k in ["privateKeyJwtConfig", "privateEndpoint", "privateEndpointOverrides", "certificateConfigurations"] { if !c[k].is_null() { return Err(AwsError::not_implemented(format!("The credential provider setting {k}"))) } }
                if let Some(m) = c["clientAuthenticationMethod"].as_str() && !m.starts_with("CLIENT_SECRET") { return Err(AwsError::not_implemented(format!("Client authentication with {m}"))) }
                let discovery = if !c["oauthDiscovery"].is_null() { c["oauthDiscovery"].clone() } else {
                    let (a, t) = match vendor(kind, text(c, "tenantId")) { Some(v) => v, None => (text(c, "authorizationEndpoint").to_string(), text(c, "tokenEndpoint").to_string()) };
                    if t.is_empty() { return Err(invalid(format!("Give authorizationEndpoint and tokenEndpoint for {kind}"))) }
                    json!({"authorizationServerMetadata": {"issuer": c["issuer"].as_str().unwrap_or(&t), "authorizationEndpoint": a, "tokenEndpoint": t}})
                };
                let client = c["clientId"].as_str().ok_or_else(|| invalid("clientId is required"))?;
                let mut shown = only(c, &["onBehalfOfTokenExchangeConfig", "tokenRefreshConfig", "clientAuthenticationMethod"]);
                (shown["oauthDiscovery"], shown["clientId"]) = (discovery, json!(client));
                let mut p = self.keep(c, "clientSecret", "clientSecretConfig", "clientSecretSource", CLIENT, format!("bedrock-agentcore-identity!default/oauth2/{name}"), "client_secret", old.as_ref(), scope)?;
                let callback = old.as_ref().map_or_else(|| uuid::Uuid::new_v4().to_string(), |o| text(o, "Callback").into());
                (p["name"], p["credentialProviderVendor"], p["credentialProviderArn"], p["Callback"], p["status"]) = (json!(name), json!(kind), json!(format!("{vault}/oauth2credentialprovider/{name}")), json!(callback), json!("READY"));
                (p["oauth2ProviderConfigOutput"], p["createdTime"], p["lastUpdatedTime"]) = (json!({what.clone(): shown}), old.as_ref().map_or(seconds(), |o| o["createdTime"].clone()), seconds());
                self.kv.put(OAUTH, name, &p)?;
                if new { super::tag(&self.kv, text(&p, "credentialProviderArn"), &input["tags"])?; }
                Ok(reply(if new { 201 } else { 200 }, self.oauth(p)))
            }
            "GetOauth2CredentialProvider" => Ok(reply(200, self.oauth(self.provider(OAUTH, name_of(&input)?)?))),
            "DeleteOauth2CredentialProvider" => {
                let name = name_of(&input)?;
                if let Some(p) = self.kv.get(OAUTH, name)? { self.kv.delete(super::TAGS, text(&p, "credentialProviderArn"))?; self.drop_secret(&p, CLIENT.0, CLIENT.2, scope); self.kv.delete(OAUTH, name)? }
                for t in self.kv.under(TOKEN, &format!("{name}\u{1f}"))? { self.kv.delete(TOKEN, text(&t, "Key"))? }
                Ok(reply(204, json!({})))
            }
            "ListOauth2CredentialProviders" => more("credentialProviders", self.kv.list(OAUTH)?.iter().map(|p| only(p, &["name", "credentialProviderVendor", "credentialProviderArn", "createdTime", "lastUpdatedTime"])).collect(), &input, 20),
            "get-token-vault" => Ok(reply(200, json!({"tokenVaultId": "default", "kmsConfiguration": {"keyType": "ServiceManagedKey"}, "lastModifiedDate": seconds()}))),
            "set-token-vault-cmk" if input["kmsConfiguration"]["keyType"] == "ServiceManagedKey" => Ok(reply(200, json!({"tokenVaultId": "default", "kmsConfiguration": {"keyType": "ServiceManagedKey"}, "lastModifiedDate": seconds()}))),

            "GetWorkloadAccessToken" | "GetWorkloadAccessTokenForUserId" | "GetWorkloadAccessTokenForJWT" => {
                let name = input["workloadName"].as_str().ok_or_else(|| invalid("workloadName is required"))?;
                self.workload(name, scope)?;
                let jwt = input["userToken"].as_str();
                let user = match op { "GetWorkloadAccessTokenForJWT" => Some(person(jwt.unwrap_or("")).map_err(|e| invalid(format!("The user token cannot be used: {e}")))?), "GetWorkloadAccessTokenForUserId" => Some(format!("id:{}", input["userId"].as_str().filter(|u| !u.is_empty()).ok_or_else(|| invalid("userId is required"))?)), _ => None };
                Ok(reply(200, json!({"workloadAccessToken": self.token_for(name, user.as_deref(), jwt)})))
            }
            "api-key" => { self.open(&input)?; Ok(reply(200, json!({"apiKey": self.api_key(text(&input, "resourceCredentialProviderName"), scope)?}))) }
            "token" => Ok(reply(200, self.resource_token(input, scope).await?)),
            "CompleteResourceTokenAuth" => {
                let id = &input["userIdentifier"];
                let user = match (id["userId"].as_str(), id["userToken"].as_str()) { (Some(u), _) => format!("id:{u}"), (_, Some(t)) => person(t).map_err(invalid)?, _ => return Err(invalid("userIdentifier needs a userId or a userToken")) };
                let uri = text(&input, "sessionUri");
                let s = self.sessions().get(uri).cloned().ok_or_else(|| missing("The sign-in session"))?;
                if s["user"] != user { return err(403, "AccessDeniedException", "The sign-in was started for another user") }
                if s["got"].is_null() { return Err(invalid("The user has not finished signing in")) }
                self.store(&s, &s["got"])?;
                if let Some(s) = self.sessions().get_mut(uri) { s["done"] = json!(true) }
                Ok(reply(200, json!({})))
            }
            _ => Err(AwsError::not_implemented(format!("AgentCore Identity {op}"))),
        }
    }

    fn provider(&self, kind: &str, name: &str) -> Result<Value> {
        let name = name.rsplit('/').next().unwrap_or(name);
        self.kv.get(kind, name)?.ok_or_else(|| missing(&format!("Credential provider {name}")))
    }
    fn oauth(&self, p: Value) -> Value {
        let url = self.callback(&p);
        let mut p = public(p);
        p["callbackUrl"] = json!(url);
        p
    }
    fn callback(&self, p: &Value) -> String {
        format!("{}/identities/oauth2/callback/{}", self.base, text(p, "Callback"))
    }
    pub fn api_key(&self, name: &str, scope: &Scope) -> Result<String> {
        self.secret(&self.provider(API_KEY, name)?, "apiKeySecretArn", scope).map_err(invalid)
    }

    // ---- OAuth ----

    async fn endpoints(&self, p: &Value) -> Result<(Value, Value)> {
        let c = p["oauth2ProviderConfigOutput"].as_object().and_then(|o| o.values().next()).cloned().unwrap_or_default();
        let d = &c["oauthDiscovery"];
        if let Some(url) = d["discoveryUrl"].as_str() {
            let v = jwt::json(&self.http, self.in_container, url).await.map_err(invalid)?;
            let about = json!({"authorizationEndpoint": v["authorization_endpoint"], "tokenEndpoint": v["token_endpoint"], "tokenEndpointAuthMethods": v["token_endpoint_auth_methods_supported"]});
            return Ok((c, about));
        }
        let about = d["authorizationServerMetadata"].clone();
        Ok((c, about))
    }
    /// Asks the provider for a token, and says when it stops working.
    async fn fetch(&self, p: &Value, mut form: Vec<(String, String)>, scope: &Scope) -> Result<Value> {
        let (c, about) = self.endpoints(p).await?;
        let secret = self.secret(p, "clientSecretArn", scope).map_err(invalid)?;
        let id = text(&c, "clientId");
        let url = reach(text(&about, "tokenEndpoint"), self.in_container).map_err(invalid)?;
        let methods = about["tokenEndpointAuthMethods"].as_array();
        let basic = match c["clientAuthenticationMethod"].as_str() { Some(m) => m == "CLIENT_SECRET_BASIC", None => methods.is_some_and(|m| m.contains(&json!("client_secret_basic")) && !m.contains(&json!("client_secret_post"))) };
        let mut r = self.http.post(url.clone()).header("accept", "application/json").header("content-type", "application/x-www-form-urlencoded");
        if basic { r = r.header("authorization", format!("Basic {}", B64.encode(format!("{}:{}", url_encode(id), url_encode(&secret))))) } else { form.push(("client_id".into(), id.into())); form.push(("client_secret".into(), secret)) }
        let body = form.iter().map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v))).collect::<Vec<_>>().join("&");
        let r = r.body(body).send().await.map_err(|e| invalid(format!("The token endpoint {url} did not answer: {e}")))?;
        let status = r.status().as_u16();
        let v: Value = r.json().await.unwrap_or_default();
        if v["access_token"].as_str().is_none_or(str::is_empty) {
            let why = [text(&v, "error"), text(&v, "error_description")].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(": ");
            return Err(invalid(format!("The provider gave no token (status {status}){}{why}", if why.is_empty() { "" } else { ": " })));
        }
        let life = v["expires_in"].as_i64().or(v["expires_in"].as_str().and_then(|s| s.parse().ok()));
        Ok(json!({"accessToken": v["access_token"], "refreshToken": v["refresh_token"], "expires": life.map(|s| now_ms() + s * 1000)}))
    }
    fn place(provider: &str, workload: &str, user: &str, scopes: &Value) -> String {
        let mut s: Vec<&str> = scopes.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        s.sort();
        format!("{provider}\u{1f}{workload}\u{1f}{user}\u{1f}{}", s.join(" "))
    }
    fn store(&self, about: &Value, token: &Value) -> Result<()> {
        let key = text(about, "key");
        self.kv.put(TOKEN, key, &json!({"Key": key, "accessToken": token["accessToken"], "refreshToken": token["refreshToken"], "expires": token["expires"]}))
    }
    /// A stored token that still works, renewed if that is possible.
    async fn stored(&self, p: &Value, key: &str, scope: &Scope) -> Result<Option<String>> {
        let Some(t) = self.kv.get(TOKEN, key)? else { return Ok(None) };
        let early = p["oauth2ProviderConfigOutput"]["customOauth2ProviderConfig"]["tokenRefreshConfig"]["refreshBeforeExpirySeconds"].as_i64().unwrap_or(30) * 1000;
        if t["expires"].as_i64().is_none_or(|e| e - early > now_ms()) { return Ok(t["accessToken"].as_str().map(String::from)) }
        if let Some(refresh) = t["refreshToken"].as_str() && let Ok(mut n) = self.fetch(p, vec![("grant_type".into(), "refresh_token".into()), ("refresh_token".into(), refresh.into())], scope).await {
            if n["refreshToken"].is_null() { n["refreshToken"] = t["refreshToken"].clone() }
            self.store(&json!({"key": key}), &n)?;
            return Ok(n["accessToken"].as_str().map(String::from));
        }
        self.kv.delete(TOKEN, key)?;
        Ok(None)
    }

    /// A token for the agent itself, without any person.
    pub async fn own_token(&self, provider: &str, workload: &str, input: &Value, scope: &Scope) -> Result<String> {
        let p = self.provider(OAUTH, provider)?;
        let extra = json!([input["customParameters"], input["audiences"], input["resources"]]);
        let key = Self::place(text(&p, "name"), workload, &if extra == json!([null, null, null]) { "own".into() } else { format!("own{extra}") }, &input["scopes"]);
        if input["forceAuthentication"] != true && let Some(t) = self.stored(&p, &key, scope).await? { return Ok(t) }
        let mut form = vec![("grant_type".to_string(), "client_credentials".to_string())];
        add(&mut form, input);
        let t = self.fetch(&p, form, scope).await?;
        self.store(&json!({"key": key}), &t)?;
        Ok(text(&t, "accessToken").into())
    }
    /// A token for a person, in exchange for the one they called the agent with.
    pub async fn exchanged(&self, provider: &str, user_token: &str, input: &Value, scope: &Scope) -> Result<String> {
        let p = self.provider(OAUTH, provider)?;
        let how = &p["oauth2ProviderConfigOutput"]["customOauth2ProviderConfig"]["onBehalfOfTokenExchangeConfig"];
        if !how["onBehalfOfAuthenticationConfig"].is_null() { return Err(AwsError::not_implemented("The credential provider setting onBehalfOfAuthenticationConfig")) }
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        let mut form = if how["grantType"] == "JWT_AUTHORIZATION_GRANT" || p["credentialProviderVendor"] == "MicrosoftOauth2" {
            vec![pair("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"), pair("assertion", user_token), pair("requested_token_use", "on_behalf_of")]
        } else { vec![pair("grant_type", "urn:ietf:params:oauth:grant-type:token-exchange"), pair("subject_token", user_token), pair("subject_token_type", "urn:ietf:params:oauth:token-type:access_token")] };
        add(&mut form, input);
        Ok(text(&self.fetch(&p, form, scope).await?, "accessToken").into())
    }

    pub async fn resource_token(&self, input: Value, scope: &Scope) -> Result<Value> {
        let who = self.open(&input)?;
        let p = self.provider(OAUTH, text(&input, "resourceCredentialProviderName"))?;
        let workload = text(&who, "workload");
        match text(&input, "oauth2Flow") {
            "M2M" => return Ok(json!({"accessToken": self.own_token(text(&p, "name"), workload, &input, scope).await?})),
            "ON_BEHALF_OF_TOKEN_EXCHANGE" => {
                let t = who["userToken"].as_str().ok_or_else(|| invalid("This flow needs a workload access token made with GetWorkloadAccessTokenForJWT"))?;
                return Ok(json!({"accessToken": self.exchanged(text(&p, "name"), t, &input, scope).await?}));
            }
            "USER_FEDERATION" => {}
            _ => return Err(invalid("oauth2Flow must be USER_FEDERATION, M2M or ON_BEHALF_OF_TOKEN_EXCHANGE")),
        }
        let user = who["user"].as_str().ok_or_else(|| invalid("This flow needs a workload access token made for a user"))?;
        let key = Self::place(text(&p, "name"), workload, user, &input["scopes"]);
        if let Some(uri) = input["sessionUri"].as_str() {
            let s = self.sessions().get(uri).cloned().ok_or_else(|| missing("The sign-in session"))?;
            if s["user"] != user { return err(403, "AccessDeniedException", "The sign-in was started for another user") }
            if s["done"] == true && let Some(t) = self.stored(&p, text(&s, "key"), scope).await? { return Ok(json!({"accessToken": t})) }
            return Ok(json!({"sessionUri": uri, "sessionStatus": if s["failed"].is_string() { "FAILED" } else { "IN_PROGRESS" }, "authorizationUrl": self.start_at(uri)}));
        }
        if input["forceAuthentication"] != true && let Some(t) = self.stored(&p, &key, scope).await? { return Ok(json!({"accessToken": t})) }
        let back = input["resourceOauth2ReturnUrl"].as_str().ok_or_else(|| invalid("resourceOauth2ReturnUrl is required for this flow"))?;
        let w = self.workload(workload, scope)?;
        if !w["allowedResourceOauth2ReturnUrls"].as_array().is_some_and(|a| a.iter().any(|u| u == back)) { return Err(invalid(format!("{back} is not one of the workload identity's allowedResourceOauth2ReturnUrls"))) }
        let (c, about) = self.endpoints(&p).await?;
        let (state, verifier) = (random(), random());
        let mut u = reqwest::Url::parse(text(&about, "authorizationEndpoint")).map_err(|_| invalid("The provider has no authorization endpoint"))?;
        {
            let mut q = u.query_pairs_mut();
            for (k, v) in input["customParameters"].as_object().into_iter().flatten() { if !["client_id", "response_type", "redirect_uri", "scope", "state", "code_challenge", "code_challenge_method"].contains(&k.as_str()) { q.append_pair(k, v.as_str().unwrap_or("")); } }
            let scopes = input["scopes"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(" ");
            q.append_pair("response_type", "code").append_pair("client_id", text(&c, "clientId")).append_pair("redirect_uri", &self.callback(&p));
            if !scopes.is_empty() { q.append_pair("scope", &scopes); }
            for r in input["resources"].as_array().into_iter().flatten().filter_map(Value::as_str) { q.append_pair("resource", r); }
            q.append_pair("state", &state).append_pair("code_challenge", &B64URL.encode(Sha256::digest(verifier.as_bytes()))).append_pair("code_challenge_method", "S256");
        }
        let uri = format!("urn:ietf:params:oauth:request_uri:{}", random());
        self.sessions().insert(uri.clone(), json!({"At": now_ms(), "user": user, "key": key, "provider": p["name"], "state": state, "verifier": verifier, "go": u.as_str(), "back": back, "customState": input["customState"], "region": scope.region, "account": scope.account()}));
        Ok(json!({"authorizationUrl": self.start_at(&uri), "sessionUri": uri, "sessionStatus": "IN_PROGRESS"}))
    }
    fn start_at(&self, uri: &str) -> String {
        format!("{}/identities/oauth2/authorize?request_uri={}", self.base, url_encode(uri))
    }

    /// The two pages a person's browser passes through while signing in.
    pub async fn browser(&self, path: &str, query: &[(String, String)]) -> Response<Body> {
        let q = |k: &str| query.iter().find(|x| x.0 == k).map_or("", |x| x.1.as_str());
        let to = |url: &str| Response::builder().status(302).header("location", url).header("cache-control", "no-store").body(Body::empty()).unwrap_or_else(|_| Response::new(Body::empty()));
        let say = |status: u16, m: &str| Response::builder().status(status).header("content-type", "text/plain; charset=utf-8").body(Body::from(m.to_string())).unwrap();
        if path == "/identities/oauth2/authorize" {
            return match self.sessions().get(q("request_uri")) { Some(s) => to(text(s, "go")), None => say(400, "This sign-in link is not valid any more. Ask the agent for a new one.") };
        }
        let id = path.rsplit('/').next().unwrap_or("");
        let found = self.sessions().iter().find(|(_, s)| !q("state").is_empty() && s["state"] == q("state") && s["got"].is_null()).map(|(k, s)| (k.clone(), s.clone()));
        let Some((uri, s)) = found else { return say(400, "This sign-in is not known, or has taken too long. Ask the agent for a new link.") };
        let go = async {
            let p = self.provider(OAUTH, text(&s, "provider")).map_err(|e| e.message)?;
            if p["Callback"] != id { return Err("It came back to the wrong address".to_string()) }
            if q("code").is_empty() { return Err([q("error"), q("error_description")].join(" ")) }
            let form = [("grant_type", "authorization_code"), ("code", q("code")), ("redirect_uri", &self.callback(&p)), ("code_verifier", text(&s, "verifier"))].map(|(a, b)| (a.to_string(), b.to_string())).to_vec();
            self.fetch(&p, form, &Scope::new("", text(&s, "region"), "bedrock-agentcore").with_account(text(&s, "account"))).await.map_err(|e| e.message)
        };
        match go.await {
            Ok(t) => {
                if let Some(s) = self.sessions().get_mut(&uri) { s["got"] = t }
                let Ok(mut u) = reqwest::Url::parse(text(&s, "back")) else { return say(400, "The return address is not valid") };
                u.query_pairs_mut().append_pair("session_id", &uri);
                if let Some(c) = s["customState"].as_str() { u.query_pairs_mut().append_pair("state", c); }
                to(u.as_str())
            }
            Err(e) => { if let Some(s) = self.sessions().get_mut(&uri) { s["failed"] = json!(e) } say(400, &format!("Signing in failed. {e}")) }
        }
    }

    /// Who has given the agents access to what, for the web interface.
    pub fn grants(&self) -> Result<Value> {
        Ok(json!(self.kv.list(TOKEN)?.iter().filter_map(|t| {
            let p: Vec<&str> = text(t, "Key").split('\u{1f}').collect();
            (p.len() == 4).then(|| json!({"provider": p[0], "workload": p[1], "user": if p[2].starts_with("own") { Value::Null } else { json!(p[2].split_once(':').map_or(p[2], |x| x.1)) }, "scopes": p[3], "expires": t["expires"], "key": t["Key"]}))
        }).collect::<Vec<_>>()))
    }
    pub fn revoke(&self, key: &str) -> Result<()> {
        self.kv.delete(TOKEN, key)
    }
}
fn add(form: &mut Vec<(String, String)>, input: &Value) {
    let scopes = input["scopes"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(" ");
    if !scopes.is_empty() { form.push(("scope".into(), scopes)) }
    for (k, name) in [("audiences", "audience"), ("resources", "resource")] { for v in input[k].as_array().into_iter().flatten().filter_map(Value::as_str) { form.push((name.into(), v.into())) } }
    for (k, v) in input["customParameters"].as_object().into_iter().flatten() { if !form.iter().any(|f| f.0 == *k) { form.push((k.clone(), v.as_str().unwrap_or("").into())) } }
}
pub fn workload_arn(scope: &Scope, name: &str) -> String {
    format!("arn:aws:bedrock-agentcore:{}:{}:workload-identity-directory/default/workload-identity/{name}", scope.region, scope.account())
}
/// Names the person behind a checked token, for the workload token an agent receives.
pub fn person_of(claims: &Value) -> String {
    format!("jwt:{}|{}", text(claims, "iss"), text(claims, "sub"))
}
