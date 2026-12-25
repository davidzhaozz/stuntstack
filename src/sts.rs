use crate::{Scope, error::AwsError, util::parse_form, xml::tag};
use axum::{body::{Body, to_bytes}, http::{Request, Response}};

pub async fn handle(req: Request<Body>, scope: &Scope, request_id: &str) -> Response<Body> {
    let query = req.uri().query().unwrap_or("").to_string();
    let form = match to_bytes(req.into_body(), 1 << 20).await {
        Ok(b) => parse_form(&format!("{query}&{}", String::from_utf8_lossy(&b))).unwrap_or_default(),
        Err(_) => vec![],
    };
    let action = form.iter().find(|(k, _)| k == "Action").map_or("", |(_, v)| v);
    if action != "GetCallerIdentity" {
        return AwsError::not_implemented(format!("sts:{action}")).query_response(request_id);
    }
    let account = scope.account();
    Response::builder()
        .header("content-type", "text/xml")
        .body(Body::from(format!(
            "<GetCallerIdentityResponse xmlns=\"https://sts.amazonaws.com/doc/2011-06-15/\"><GetCallerIdentityResult>{}{}{}</GetCallerIdentityResult><ResponseMetadata>{}</ResponseMetadata></GetCallerIdentityResponse>",
            tag("Arn", format!("arn:aws:iam::{account}:root")), tag("UserId", account), tag("Account", account), tag("RequestId", request_id)
        )))
        .unwrap()
}
