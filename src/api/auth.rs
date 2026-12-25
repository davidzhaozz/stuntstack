//! Who may call a route: signed tokens, functions that decide, and API keys.
use super::{Api, Call, members};
use crate::{jwt, lambda::Options};
use serde_json::{Value, json};

pub enum Verdict {
    /// Allowed, with what the authorizer said about the caller.
    Yes(Value),
    Unauthorized,
    Forbidden,
    /// The authorizer itself failed.
    Broken(String),
}

impl Api {
    pub(super) async fn jwt(&self, a: &Value, scopes: &Value, c: &Call) -> Verdict {
        let source = a["identitySource"].as_array().and_then(|s| s.first()).and_then(Value::as_str).unwrap_or("$request.header.Authorization");
        let Some(token) = super::http::find(source, c, &json!({}), &json!({})).and_then(|v| v.as_str().map(String::from)) else { return Verdict::Unauthorized };
        let token = token.strip_prefix("Bearer ").or(token.strip_prefix("bearer ")).unwrap_or(&token).trim();
        let go = async {
            let issuer = a["jwtConfiguration"]["issuer"].as_str().unwrap_or("");
            let said = jwt::claims(token)?;
            if said["iss"] != issuer {
                return Err(format!("its issuer is {}, not {issuer}", said["iss"]));
            }
            if !jwt::method(token).starts_with("RS") {
                return Err("API Gateway accepts only RSA signatures".into());
            }
            let wanted = &a["jwtConfiguration"]["audience"];
            if wanted.as_array().is_some_and(|w| !w.is_empty()) && !jwt::has(if said["aud"].is_null() { &said["client_id"] } else { &said["aud"] }, wanted) {
                return Err("its audience is not one the API accepts".into());
            }
            jwt::verify(&self.http, self.in_container, &format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/')), token).await
        };
        let claims = match go.await {
            Ok(c) => c,
            Err(e) => {
                println!("api refused a token: {e}");
                return Verdict::Unauthorized;
            }
        };
        let granted = jwt::scopes(&claims);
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
