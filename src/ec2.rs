//! EC2: only the question CDK asks before it deploys a network, which zones there are.
use crate::{Scope, error::AwsError, query, xml::{escape, tag}};
use axum::{body::Body, http::{Request, Response}};

pub async fn handle(req: Request<Body>, scope: &Scope, request_id: &str) -> Response<Body> {
    let fail = |e: AwsError| Response::builder().status(e.status).header("content-type", "text/xml").body(Body::from(format!("<Response><Errors><Error><Code>{}</Code><Message>{}</Message></Error></Errors><RequestID>{request_id}</RequestID></Response>", e.code, escape(&e.message)))).unwrap();
    let (op, input) = match query::read(req).await { Ok(x) => x, Err(e) => return fail(e) };
    // It takes no names or filters here, and says so instead of ignoring them.
    if op != "DescribeAvailabilityZones" || ["Filter", "ZoneName", "ZoneId"].iter().any(|k| !input[*k].is_null()) {
        return fail(AwsError::not_implemented(if op == "DescribeAvailabilityZones" { "Choosing zones by name, ID or filter".into() } else { format!("ec2:{op}") }));
    }
    let r = &scope.region;
    let zones: String = ["a", "b", "c"].iter().enumerate().map(|(i, z)| format!("<item>{}{}{}{}{}{}{}</item>", tag("zoneName", format!("{r}{z}")), tag("zoneState", "available"), tag("regionName", r), tag("zoneId", format!("{r}-az{}", i + 1)), tag("groupName", r), tag("optInStatus", "opt-in-not-required"), tag("zoneType", "availability-zone"))).collect();
    Response::builder().header("content-type", "text/xml").body(Body::from(format!("<{op}Response xmlns=\"http://ec2.amazonaws.com/doc/2016-11-15/\"><requestId>{request_id}</requestId><availabilityZoneInfo>{zones}</availabilityZoneInfo></{op}Response>"))).unwrap()
}
