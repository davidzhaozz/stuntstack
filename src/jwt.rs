//! Checks signed tokens against the keys their issuer publishes.
use crate::util::{now_ms, reach};
use aws_lc_rs::signature::{self as sig, RsaPublicKeyComponents, UnparsedPublicKey};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD as B64URL};
use serde_json::Value;
use std::{collections::HashMap, sync::{LazyLock, Mutex}, time::Duration};

/// What an issuer says about itself, its keys, and when both were read.
static KEYS: LazyLock<Mutex<HashMap<String, (i64, Value, Value)>>> = LazyLock::new(Default::default);

async fn issuer(http: &reqwest::Client, in_container: bool, url: &str, fresh: bool) -> Result<(Value, Value), String> {
    if !fresh && let Some((at, a, k)) = KEYS.lock().unwrap_or_else(|e| e.into_inner()).get(url) && now_ms() - at < 300_000 {
        return Ok((a.clone(), k.clone()));
    }
    let about = json(http, in_container, url).await?;
    let keys = json(http, in_container, about["jwks_uri"].as_str().ok_or("the issuer's configuration names no jwks_uri")?).await?;
    KEYS.lock().unwrap_or_else(|e| e.into_inner()).insert(url.into(), (now_ms(), about.clone(), keys.clone()));
    Ok((about, keys))
}
pub async fn json(http: &reqwest::Client, in_container: bool, url: &str) -> Result<Value, String> {
    let r = http.get(reach(url, in_container)?).timeout(Duration::from_secs(5)).send().await.map_err(|e| format!("{url} did not answer: {e}"))?;
    r.json().await.map_err(|e| format!("{url} did not answer with JSON: {e}"))
}

fn open(s: &str) -> Result<Vec<u8>, String> {
    B64URL.decode(s.trim_end_matches('=')).map_err(|_| "it is not a JWT".to_string())
}
/// How a token says it is signed.
pub fn method(token: &str) -> String {
    open(token.split('.').next().unwrap_or("")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|h| h["alg"].as_str().map(String::from)).unwrap_or_default()
}
/// What a token says, before anyone has checked it.
pub fn claims(token: &str) -> Result<Value, String> {
    serde_json::from_slice(&open(token.split('.').nth(1).ok_or("it is not a JWT")?)?).map_err(|_| "it is not a JWT".into())
}

/// Checks the signature, the times, and the issuer. `discovery` is the address of the issuer's OpenID configuration.
pub async fn verify(http: &reqwest::Client, in_container: bool, discovery: &str, token: &str) -> Result<Value, String> {
    let mut parts = token.split('.');
    let (h, p, s) = (parts.next().unwrap_or(""), parts.next().ok_or("it is not a JWT")?, parts.next().ok_or("it is not a JWT")?);
    let head: Value = serde_json::from_slice(&open(h)?).map_err(|_| "it is not a JWT")?;
    let claims = claims(token)?;
    let now = now_ms() / 1000;
    if claims["exp"].as_f64().is_none_or(|e| e <= now as f64) { return Err("it has expired".into()) }
    if ["nbf", "iat"].iter().any(|k| claims[*k].as_f64().is_some_and(|t| t > now as f64 + 60.0)) { return Err("it is not valid yet".into()) }
    let find = |keys: &Value| keys["keys"].as_array().and_then(|k| k.iter().find(|k| head["kid"].is_null() || k["kid"] == head["kid"]).cloned());
    let (about, keys) = issuer(http, in_container, discovery, false).await?;
    if !about["issuer"].is_null() && claims["iss"] != about["issuer"] { return Err(format!("its issuer is {}, not {}", claims["iss"], about["issuer"])) }
    let key = match find(&keys) {
        Some(k) => k,
        // The issuer may have new keys.
        None => find(&issuer(http, in_container, discovery, true).await?.1).ok_or("the issuer has no key with its kid")?,
    };
    let (said, signature) = (format!("{h}.{p}"), open(s)?);
    let field = |k: &str| open(key[k].as_str().unwrap_or(""));
    let alg = head["alg"].as_str().unwrap_or("");
    let good = match alg {
        "ES256" | "ES384" => {
            let point = [vec![4], field("x")?, field("y")?].concat();
            UnparsedPublicKey::new(if alg == "ES256" { &sig::ECDSA_P256_SHA256_FIXED } else { &sig::ECDSA_P384_SHA384_FIXED }, point).verify(said.as_bytes(), &signature).is_ok()
        }
        _ => {
            let method = match alg { "RS256" => &sig::RSA_PKCS1_2048_8192_SHA256, "RS384" => &sig::RSA_PKCS1_2048_8192_SHA384, "RS512" => &sig::RSA_PKCS1_2048_8192_SHA512, "PS256" => &sig::RSA_PSS_2048_8192_SHA256, _ => return Err(format!("its signature method {alg} is not accepted")) };
            let (n, e) = (field("n")?, field("e")?);
            RsaPublicKeyComponents { n: &n[..], e: &e[..] }.verify(method, said.as_bytes(), &signature).is_ok()
        }
    };
    if good { Ok(claims) } else { Err("its signature is wrong".into()) }
}

/// The scopes a token grants, in either of the usual forms.
pub fn scopes(claims: &Value) -> Vec<&str> {
    claims["scope"].as_str().or(claims["scp"].as_str()).unwrap_or("").split(' ').filter(|s| !s.is_empty()).chain(claims["scp"].as_array().into_iter().flatten().filter_map(Value::as_str)).collect()
}
/// Whether a claim is, or contains, one of the wanted values.
pub fn has(claim: &Value, wanted: &Value) -> bool {
    let wanted = wanted.as_array().cloned().unwrap_or_default();
    wanted.contains(claim) || claim.as_array().is_some_and(|a| a.iter().any(|x| wanted.contains(x)))
}
