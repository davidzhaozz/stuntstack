//! AWS's binary framing for streamed replies (application/vnd.amazon.eventstream).
use bytes::Bytes;
use crc_fast::{CrcAlgorithm::Crc32IsoHdlc, checksum};
use serde_json::Value;

fn frame(headers: &[(&str, &str)], payload: &[u8]) -> Bytes {
    let mut h = vec![];
    for (name, value) in headers {
        h.push(name.len() as u8);
        h.extend_from_slice(name.as_bytes());
        h.push(7); // a string value
        h.extend_from_slice(&(value.len() as u16).to_be_bytes());
        h.extend_from_slice(value.as_bytes());
    }
    let mut out = Vec::with_capacity(16 + h.len() + payload.len());
    out.extend_from_slice(&((16 + h.len() + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(&(h.len() as u32).to_be_bytes());
    out.extend_from_slice(&(checksum(Crc32IsoHdlc, &out) as u32).to_be_bytes());
    out.extend_from_slice(&h);
    out.extend_from_slice(payload);
    out.extend_from_slice(&(checksum(Crc32IsoHdlc, &out) as u32).to_be_bytes());
    out.into()
}

/// An event whose content is bytes rather than JSON.
pub fn raw(kind: &str, content: &str, payload: &[u8]) -> Bytes {
    frame(&[(":event-type", kind), (":content-type", content), (":message-type", "event")], payload)
}

pub fn event(kind: &str, payload: &Value) -> Bytes {
    frame(
        &[(":event-type", kind), (":content-type", "application/json"), (":message-type", "event")],
        payload.to_string().as_bytes(),
    )
}

pub fn exception(kind: &str, message: &str) -> Bytes {
    frame(
        &[(":exception-type", kind), (":content-type", "application/json"), (":message-type", "exception")],
        serde_json::json!({"message": message}).to_string().as_bytes(),
    )
}
