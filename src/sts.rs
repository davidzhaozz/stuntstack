//! Security Token Service: who am I, and temporary credentials for a role.
use crate::{Scope, error::{AwsError, Result}, iam::Iam, kv::Kv, query, secrets::pick, util::{iso, now_ms}};
use axum::{body::Body, http::{Request, Response}};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD as B64};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const SESSION: &str = "sts-session";
const LETTERS: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

fn mark(b: &[u8]) -> u16 {
    let d = Sha256::digest([b"stuntstack", b].concat());
    u16::from_be_bytes([d[0], d[1]]) & 0x0fff
}

/// Makes an access key that carries its account number, as AWS keys do. A check value
/// tells these keys from real ones, which must keep using the default account.
pub fn new_key(prefix: &str, account: &str) -> Result<(String, String)> {
    let random = uuid::Uuid::new_v4();
    let r = random.as_bytes();
    let mut b = [0u8; 10];
    b[..6].copy_from_slice(&((account.parse::<u64>().unwrap_or(0) << 7) | (r[0] & 0x7f) as u64).to_be_bytes()[2..]);
    b[6..8].copy_from_slice(&r[1..3]);
    b[8] = r[3] & 0xf0;
    let m = mark(&b[..9]);
    b[8] |= (m >> 8) as u8;
    b[9] = m as u8;
    let n = b.iter().fold(0u128, |n, x| n << 8 | *x as u128);
    let id: String = (0..16).rev().map(|i| LETTERS[(n >> (i * 5)) as usize & 31] as char).collect();
    let letters: Vec<char> = ('a'..='z').chain('A'..='Z').chain('0'..='9').chain(['/', '+']).collect();
    Ok((format!("{prefix}{id}"), pick(&letters, 40)?))
}

/// The account inside a key made here.
pub fn account_of(key: &str) -> Option<String> {
    let rest = key.strip_prefix("AKIA").or(key.strip_prefix("ASIA")).filter(|r| r.len() == 16)?;
    let n = rest.bytes().try_fold(0u128, |n, c| Some(n << 5 | LETTERS.iter().position(|l| *l == c)? as u128))?;
    let b: [u8; 10] = n.to_be_bytes()[6..].try_into().unwrap();
    let mut plain = b;
    plain[8] &= 0xf0;
    let account = (n >> 39) & 0xff_ffff_ffff;
    (mark(&plain[..9]) == u16::from_be_bytes([b[8] & 0x0f, b[9]])).then(|| format!("{account:012}"))
}

pub async fn handle(iam: &Iam, kv: &Kv, req: Request<Body>, scope: &Scope, request_id: &str) -> Response<Body> {
    let r = match query::read(req).await {
        Ok((action, input)) => call(iam, kv, &action, &input, scope).map(|v| query::reply(&action, "https://sts.amazonaws.com/doc/2011-06-15/", request_id, &v)),
        Err(e) => Err(e),
    };
    r.unwrap_or_else(|e| e.query_response(request_id))
}

fn bad(m: impl Into<String>) -> AwsError {
    AwsError::new(400, "ValidationError", m)
}
fn need<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().filter(|s| !s.is_empty()).ok_or_else(|| bad(format!("{k} must be given")))
}

fn identity(iam: &Iam, kv: &Kv, scope: &Scope) -> Result<(String, String)> {
    if let Some(s) = kv.get(SESSION, &scope.access_key)? {
        return Ok((s["arn"].as_str().unwrap_or("").into(), s["user"].as_str().unwrap_or("").into()));
    }
    if let Some(u) = iam.owner(scope)? {
        return Ok((u["arn"].as_str().unwrap_or("").into(), u["id"].as_str().unwrap_or("").into()));
    }
    Ok((format!("arn:aws:iam::{}:root", scope.account()), scope.account().into()))
}

/// Temporary credentials that say who they belong to.
pub fn credentials(kv: &Kv, account: &str, arn: &str, user: &str, seconds: i64) -> Result<Value> {
    let now = now_ms();
    for s in kv.list(SESSION)?.iter().filter(|s| s["expires"].as_i64().is_some_and(|at| at < now)) {
        kv.delete(SESSION, s["key"].as_str().unwrap_or(""))?;
    }
    let (key, secret) = new_key("ASIA", account)?;
    let expires = now + seconds * 1000;
    kv.put(SESSION, &key, &json!({"key": key, "arn": arn, "user": user, "expires": expires}))?;
    let token = base64::prelude::BASE64_STANDARD.encode([uuid::Uuid::new_v4().as_bytes().as_slice(), key.as_bytes(), &[7; 64]].concat());
    Ok(json!({"AccessKeyId": key, "SecretAccessKey": secret, "SessionToken": token, "Expiration": iso(expires)}))
}

fn call(iam: &Iam, kv: &Kv, action: &str, input: &Value, scope: &Scope) -> Result<Value> {
    let seconds = |default: i64, max: i64| match input["DurationSeconds"].as_str() {
        None => Ok(default),
        Some(s) => s.parse::<i64>().ok().filter(|n| *n >= 900 && *n <= max).ok_or_else(|| bad("The requested DurationSeconds exceeds the MaxSessionDuration set for this role.")),
    };
    match action {
        "GetCallerIdentity" => {
            let (arn, user) = identity(iam, kv, scope)?;
            Ok(json!({"Arn": arn, "UserId": user, "Account": scope.account()}))
        }
        "GetSessionToken" => {
            let (arn, user) = identity(iam, kv, scope)?;
            Ok(json!({"Credentials": credentials(kv, scope.account(), &arn, &user, seconds(43200, 129600)?)?}))
        }
        "GetAccessKeyInfo" => Ok(json!({"Account": account_of(need(input, "AccessKeyId")?).unwrap_or(scope.account().into())})),
        "AssumeRole" | "AssumeRoleWithWebIdentity" => {
            let role = need(input, "RoleArn")?;
            let session = need(input, "RoleSessionName")?;
            if !(2..=64).contains(&session.len()) {
                let limit = if session.len() < 2 { "greater than or equal to 2" } else { "less than or equal to 64" };
                return Err(bad(format!("1 validation error detected: Value '{session}' at 'roleSessionName' failed to satisfy constraint: Member must have length {limit}")));
            }
            if !session.bytes().all(|b| b.is_ascii_alphanumeric() || b"_+=,.@-".contains(&b)) {
                return Err(bad(format!("1 validation error detected: Value '{session}' at 'roleSessionName' failed to satisfy constraint: Member must satisfy regular expression pattern: [\\w+=,.@-]*")));
            }
            let mut out = json!({});
            if action == "AssumeRoleWithWebIdentity" {
                let claims: Value = need(input, "WebIdentityToken")?.split('.').nth(1).and_then(|p| B64.decode(p.trim_end_matches('=')).ok()).and_then(|b| serde_json::from_slice(&b).ok())
                    .ok_or_else(|| AwsError::new(400, "InvalidIdentityToken", "The web identity token that was passed could not be read as a JWT"))?;
                out = json!({"SubjectFromWebIdentityToken": claims["sub"], "Audience": claims["aud"], "Provider": claims["iss"]});
            }
            let r = match iam.role(role)? {
                Some(r) => r,
                None => {
                    let who = identity(iam, kv, scope)?.0;
                    return Err(AwsError::new(403, "AccessDenied", format!("User: {who} is not authorized to perform: sts:{action} on resource: {role} (this role does not exist here; create it with IAM or add it to the seed file)")));
                }
            };
            let (account, name, id) = (role.split(':').nth(4).unwrap_or(""), r["name"].as_str().unwrap_or(""), r["id"].as_str().unwrap_or(""));
            let arn = format!("arn:aws:sts::{account}:assumed-role/{name}/{session}");
            let user = format!("{id}:{session}");
            out["Credentials"] = credentials(kv, account, &arn, &user, seconds(3600, r["max"].as_i64().unwrap_or(3600))?)?;
            out["AssumedRoleUser"] = json!({"AssumedRoleId": user, "Arn": arn});
            if !input["SourceIdentity"].is_null() {
                out["SourceIdentity"] = input["SourceIdentity"].clone();
            }
            Ok(out)
        }
        _ => Err(AwsError::not_implemented(format!("sts:{action}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keys_carry_their_account() {
        for a in ["000000000000", "123456789012", "999999999999"] {
            let (k, secret) = new_key("AKIA", a).unwrap();
            assert_eq!((k.len(), secret.len(), account_of(&k).as_deref()), (20, 40, Some(a)));
        }
        // Real keys and made-up ones are left alone.
        for k in ["AKIAIOSFODNN7EXAMPLE", "test", "AKIA", "123456789012"] {
            assert_eq!(account_of(k), None);
        }
    }
}
