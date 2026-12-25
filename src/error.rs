//! One error type for every service; each protocol renders it its own way.
use crate::xml::escape;
use axum::{body::Body, http::Response};

#[derive(Debug, Clone)]
pub struct AwsError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

pub type Result<T> = std::result::Result<T, AwsError>;

pub fn err<T>(status: u16, code: &'static str, message: impl Into<String>) -> Result<T> {
    Err(AwsError::new(status, code, message))
}

impl AwsError {
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code, message: message.into() }
    }

    pub fn not_implemented(what: impl std::fmt::Display) -> Self {
        Self::new(501, "NotImplemented", format!("{what} is not implemented by this emulator yet"))
    }

    pub fn s3_response(&self, resource: &str, request_id: &str) -> Response<Body> {
        let mut r = Response::builder().status(self.status);
        // 304 must not carry a body.
        if self.status == 304 {
            return r.body(Body::empty()).unwrap();
        }
        r = r.header("content-type", "application/xml");
        r.body(Body::from(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Error><Code>{}</Code><Message>{}</Message><Resource>{}</Resource><RequestId>{}</RequestId></Error>",
            self.code, escape(&self.message), escape(resource), request_id
        )))
        .unwrap()
    }

    pub fn query_response(&self, request_id: &str) -> Response<Body> {
        Response::builder()
            .status(self.status)
            .header("content-type", "text/xml")
            .body(Body::from(format!(
                "<ErrorResponse><Error><Type>Sender</Type><Code>{}</Code><Message>{}</Message></Error><RequestId>{}</RequestId></ErrorResponse>",
                self.code, escape(&self.message), request_id
            )))
            .unwrap()
    }

    pub fn json_response(&self) -> Response<Body> {
        Response::builder()
            .status(self.status)
            .header("content-type", "application/x-amz-json-1.1")
            .header("x-amzn-errortype", self.code)
            .body(Body::from(
                serde_json::json!({"__type": self.code, "message": self.message}).to_string(),
            ))
            .unwrap()
    }
}

impl From<std::io::Error> for AwsError {
    fn from(e: std::io::Error) -> Self {
        Self::new(500, "InternalError", format!("storage error: {e}"))
    }
}
impl From<rusqlite::Error> for AwsError {
    fn from(e: rusqlite::Error) -> Self {
        Self::new(500, "InternalError", format!("database error: {e}"))
    }
}
impl From<tokio::task::JoinError> for AwsError {
    fn from(e: tokio::task::JoinError) -> Self {
        Self::new(500, "InternalError", format!("task failed: {e}"))
    }
}
