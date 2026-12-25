//! The JSON protocol used by SQS, EventBridge, DynamoDB and most newer services.
use crate::error::{AwsError, Result};
use axum::{body::{Body, to_bytes}, http::{Request, Response}};
use serde_json::{Value, json};

/// Splits a request into its operation name and input.
pub async fn read(req: Request<Body>, limit: usize) -> Result<(String, Value)> {
    let target = req.headers().get("x-amz-target").and_then(|v| v.to_str().ok()).and_then(|t| t.split_once('.')).map(|t| t.1.to_string());
    let op = target.ok_or_else(|| {
        AwsError::new(400, "UnknownOperationException", "The request names no operation. Older SDKs that use the XML protocol for this service are not supported")
    })?;
    let body = to_bytes(req.into_body(), limit).await.map_err(|_| AwsError::new(413, "RequestEntityTooLarge", "The request is too large"))?;
    let input = if body.is_empty() { json!({}) } else {
        serde_json::from_slice(&body).map_err(|e| AwsError::new(400, "SerializationException", e.to_string()))?
    };
    Ok((op, input))
}

pub fn reply(v: &Value) -> Response<Body> {
    Response::builder().header("content-type", "application/x-amz-json-1.0").body(Body::from(v.to_string())).unwrap()
}
