//! Who may call a route: signed tokens, functions that decide, and API keys.
use super::{Api, Call, members};
use crate::{lambda::Options, util::now_ms};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD as B64URL};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::{LazyLock, Mutex}, time::Duration};

/// Signing keys by issuer, and when they were read.
static KEYS: LazyLock<Mutex<HashMap<String, (i64, Value)>>> = LazyLock::new(Default::default);

pub enum Verdict {
    /// Allowed, with what the authorizer said about the caller.
    Yes(Value),
    Unauthorized,
    Forbidden,
    /// The authorizer itself failed.
    Broken(String),
}

impl Api {
    async fn signing_keys(&self, issuer: &str, fresh: bool) -> Result<Value, String> {
        if !fresh && let Some((at, k)) = KEYS.lock().unwrap_or_else(|e| e.into_inner()).get(issuer) && now_ms() - at < 300_000 {
            return Ok(k.clone());
        }
        let get = async |url: String| -> Result<Value, String> {
            let url = crate::util::reach(&url, self.in_container)?;
            let r = self.http.get(url).timeout(Duration::from_secs(5)).send().await.map_err(|e| e.to_string())?;
            r.json().await.map_err(|e| e.to_string())
        };
        let about = get(format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/'))).await?;
        let keys = get(about["jwks_uri"].as_str().ok_or("the issuer's configuration names no jwks_uri")?.into()).await?;
        KEYS.lock().unwrap_or_else(|e| e.into_inner()).insert(issuer.into(), (now_ms(), keys.clone()));
        Ok(keys)
    }

    pub(super) async fn jwt(&self, a: &Value, scopes: &Value, c: &Call) -> Verdict {
        let source = a["identitySource"].as_array().and_then(|s| s.first()).and_then(Value::as_str).unwrap_or("$request.header.Authorization");
        let Some(token) = super::http::find(source, c, &json!({}), &json!({})).and_then(|v| v.as_str().map(String::from)) else { return Verdict::Unauthorized };
        let token = token.strip_prefix("Bearer ").or(token.strip_prefix("bearer ")).unwrap_or(&token).trim();
        let go = async {
            let mut parts = token.split('.');
            let (h, p, s) = (parts.next().unwrap_or(""), parts.next().ok_or("it is not a JWT")?, parts.next().ok_or("it is not a JWT")?);
            let open = |s: &str| B64URL.decode(s.trim_end_matches('=')).map_err(|_| "it is not a JWT".to_string());
            let (head, claims): (Value, Value) = (serde_json::from_slice(&open(h)?).map_err(|e| e.to_string())?, serde_json::from_slice(&open(p)?).map_err(|e| e.to_string())?);
            let issuer = a["jwtConfiguration"]["issuer"].as_str().unwrap_or("");
            if claims["iss"] != issuer {
                return Err(format!("its issuer is {}, not {issuer}", claims["iss"]));
            }
            let now = now_ms() / 1000;
            if claims["exp"].as_f64().is_none_or(|e| e <= now as f64) {
                return Err("it has expired".into());
            }
            if ["nbf", "iat"].iter().any(|k| claims[*k].as_f64().is_some_and(|t| t > now as f64 + 60.0)) {
                return Err("it is not valid yet".into());
            }
            let wanted = a["jwtConfiguration"]["audience"].as_array().cloned().unwrap_or_default();
            let has = |v: &Value| wanted.contains(v) || v.as_array().is_some_and(|a| a.iter().any(|x| wanted.contains(x)));
            if !wanted.is_empty() && !(if claims["aud"].is_null() { has(&claims["client_id"]) } else { has(&claims["aud"]) }) {
                return Err("its audience is not one the API accepts".into());
            }
            let find = |keys: &Value| keys["keys"].as_array().and_then(|k| k.iter().find(|k| head["kid"].is_null() || k["kid"] == head["kid"]).cloned());
            let key = match find(&self.signing_keys(issuer, false).await?) {
                Some(k) => k,
                // The issuer may have new keys.
                None => find(&self.signing_keys(issuer, true).await?).ok_or("the issuer has no key with its kid")?,
            };
            use aws_lc_rs::signature::{RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_2048_8192_SHA384, RSA_PKCS1_2048_8192_SHA512, RsaPublicKeyComponents};
            let method = match head["alg"].as_str() { Some("RS256") => &RSA_PKCS1_2048_8192_SHA256, Some("RS384") => &RSA_PKCS1_2048_8192_SHA384, Some("RS512") => &RSA_PKCS1_2048_8192_SHA512, _ => return Err("API Gateway accepts only RSA signatures".into()) };
            let (n, e) = (open(key["n"].as_str().unwrap_or(""))?, open(key["e"].as_str().unwrap_or(""))?);
            RsaPublicKeyComponents { n: &n[..], e: &e[..] }.verify(method, format!("{h}.{p}").as_bytes(), &open(s)?).map_err(|_| "its signature is wrong")?;
            Ok::<_, String>(claims)
        };
        let claims = match go.await {
            Ok(c) => c,
            Err(e) => {
                println!("api refused a token: {e}");
                return Verdict::Unauthorized;
            }
        };
        let granted: Vec<&str> = claims["scope"].as_str().or(claims["scp"].as_str()).unwrap_or("").split(' ').filter(|s| !s.is_empty()).chain(claims["scp"].as_array().into_iter().flatten().filter_map(Value::as_str)).collect();
        let needed: Vec<&str> = scopes.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if !needed.is_empty() && !needed.iter().any(|n| granted.contains(n)) {
            return Verdict::Forbidden;
        }
        // Functions receive every claim as text.
        let text: serde_json::Map<_, _> = members(&claims).map(|(k, v)| (k.clone(), match v {
            Value::String(_) => v.clone(),
            Value::Array(a) => json!(format!("[{}]", a.iter().map(|x| x.as_str().map_or(x.to_string(), String::from)).collect::<Vec<_>>().join(" "))),
            v => json!(v.to_string()),
        })).collect();
        Verdict::Yes(json!({"jwt": {"claims": text, "scopes": if needed.is_empty() { Value::Null } else { json!(granted) }}}))
    }

    /// Asks a function whether a call may go ahead.
    pub(super) async fn ask(&self, uri: &str, event: Value, arn: &str, simple: bool) -> Verdict {
        let Some(f) = function_of(uri) else { return Verdict::Broken("the authorizer's address is not a function".into()) };
        let done = match self.lambda.invoke(f, event.to_string().into(), Options::default()).await {
            Ok(d) => d,
            Err(e) => return Verdict::Broken(format!("the authorizer could not run: {}", e.message)),
        };
        let failed = done.error.is_some();
        let v: Value = serde_json::from_slice(&done.bytes().await).unwrap_or_default();
        if failed {
            // Raising "Unauthorized" is how a function asks for a 401.
            return if v["errorMessage"] == "Unauthorized" { Verdict::Unauthorized } else { Verdict::Broken(format!("the authorizer failed: {v}")) };
        }
        if simple {
            return match v["isAuthorized"].as_bool() {
                Some(true) => Verdict::Yes(json!({"lambda": v["context"]})),
                Some(false) => Verdict::Forbidden,
                None => Verdict::Broken("the authorizer's answer has no isAuthorized".into()),
            };
        }
        let doc = &v["policyDocument"];
        if v["principalId"].is_null() || doc["Statement"].is_null() {
            return Verdict::Broken("the authorizer's answer needs a principalId and a policyDocument".into());
        }
        let one = |v: &Value| v.as_array().cloned().unwrap_or_else(|| vec![v.clone()]);
        let mut allowed = false;
        for s in one(&doc["Statement"]) {
            let action = one(&s["Action"]).iter().filter_map(Value::as_str).any(|a| like(&a.to_lowercase(), "execute-api:invoke"));
            if action && one(&s["Resource"]).iter().filter_map(Value::as_str).any(|r| like(r, arn)) {
                if s["Effect"] == "Deny" {
                    return Verdict::Forbidden;
                }
                allowed |= s["Effect"] == "Allow";
            }
        }
        if !allowed {
            return Verdict::Forbidden;
        }
        let mut out = v["context"].as_object().cloned().unwrap_or_default();
        out.insert("principalId".into(), v["principalId"].clone());
        Verdict::Yes(Value::Object(out))
    }
}

/// Compares with `*` and `?` standing for anything.
fn like(p: &str, s: &str) -> bool {
    let (p, s): (Vec<char>, Vec<char>) = (p.chars().collect(), s.chars().collect());
    let (mut i, mut j, mut star) = (0, 0, None);
    while j < s.len() {
        if i < p.len() && p[i] == '*' {
            star = Some((i, j));
            i += 1;
        } else if i < p.len() && (p[i] == '?' || p[i] == s[j]) {
            (i, j) = (i + 1, j + 1);
        } else if let Some((a, b)) = star {
            star = Some((a, b + 1));
            (i, j) = (a + 1, b + 1);
        } else {
            return false;
        }
    }
    p[i..].iter().all(|c| *c == '*')
}

/// The function inside an integration address.
pub fn function_of(uri: &str) -> Option<&str> {
    let uri = uri.split_once("/functions/").map_or(uri, |u| u.1.trim_end_matches("/invocations"));
    uri.starts_with("arn:aws:lambda:").then_some(uri)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wildcards_and_addresses() {
        assert!(like("arn:*/GET/a*", "arn:x:y/dev/GET/abc") && like("*", "") && !like("a?c", "ac") && !like("a*b", "abc"));
        assert_eq!(function_of("arn:aws:apigateway:us-east-1:lambda:path/2015-03-31/functions/arn:aws:lambda:us-east-1:1:function:f:live/invocations"), Some("arn:aws:lambda:us-east-1:1:function:f:live"));
        assert_eq!(function_of("http://x"), None);
    }
}
