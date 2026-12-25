//! Tokens that callers show to agents and gateways, checked against the rules they were given.
use super::invalid;
use crate::{error::{AwsError, Result}, jwt};
use axum::http::HeaderMap;
use serde_json::Value;

/// Refuses rules that are incomplete, or that nothing here would check.
pub fn check(conf: &Value) -> Result<()> {
    let a = &conf["customJWTAuthorizer"];
    if !a["discoveryUrl"].as_str().is_some_and(|u| u.ends_with("/.well-known/openid-configuration") || u.ends_with("/.well-known/oauth-authorization-server")) {
        return Err(invalid("customJWTAuthorizer.discoveryUrl must end in /.well-known/openid-configuration"));
    }
    for k in ["privateEndpoint", "privateEndpointOverrides", "certificateConfigurations", "allowedWorkloadConfiguration", "advertisedScopeMapping"] {
        if !a[k].is_null() { return Err(AwsError::not_implemented(format!("The authorizer setting {k}"))) }
    }
    Ok(())
}

/// The caller's token and what it says, or the status and the reason for refusing it.
pub async fn allowed(http: &reqwest::Client, in_container: bool, conf: &Value, headers: &HeaderMap) -> std::result::Result<(String, Value), (u16, String)> {
    let a = &conf["customJWTAuthorizer"];
    let shown = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("");
    let token = shown.split_once(' ').filter(|(k, _)| k.eq_ignore_ascii_case("bearer")).map(|x| x.1.trim()).ok_or((401, "there is no Bearer token".to_string()))?;
    let c = jwt::verify(http, in_container, a["discoveryUrl"].as_str().unwrap_or(""), token).await.map_err(|e| (401, e))?;
    let limits = |k: &str| a[k].as_array().is_some_and(|l| !l.is_empty());
    if limits("allowedAudience") && !jwt::has(&c["aud"], &a["allowedAudience"]) { return Err((401, format!("its audience {} is not allowed", c["aud"]))) }
    let client = if c["client_id"].is_null() { &c["azp"] } else { &c["client_id"] };
    if limits("allowedClients") && !jwt::has(client, &a["allowedClients"]) { return Err((401, format!("its client {client} is not allowed"))) }
    for r in a["customClaims"].as_array().into_iter().flatten() {
        let name = r["inboundTokenClaimName"].as_str().unwrap_or("");
        if !fits(&c[name], &r["authorizingClaimMatchValue"]) { return Err((401, format!("its claim {name} does not match"))) }
    }
    let granted = jwt::scopes(&c);
    if limits("allowedScopes") && !a["allowedScopes"].as_array().unwrap().iter().any(|s| s.as_str().is_some_and(|s| granted.contains(&s))) { return Err((403, "it has none of the allowed scopes".into())) }
    Ok((token.into(), c))
}

fn fits(claim: &Value, rule: &Value) -> bool {
    let (one, many) = (&rule["claimMatchValue"]["matchValueString"], &rule["claimMatchValue"]["matchValueStringList"]);
    let list = claim.as_array();
    match rule["claimMatchOperator"].as_str().unwrap_or("") {
        "EQUALS" => claim.is_string() && claim == one,
        "CONTAINS" => list.is_some_and(|l| l.contains(one)),
        "CONTAINS_ANY" => list.is_some_and(|l| many.as_array().is_some_and(|m| m.iter().any(|x| l.contains(x)))),
        _ => false,
    }
}
