//! Bedrock's model calls, answered by Ollama or passed on to real Bedrock.
use crate::{
    error::{AwsError, Result},
    eventstream::{event, exception},
    model::{Call, Model, Provider, Settings},
    util::{iso, now_ms, url_decode},
};
use axum::{body::{Body, to_bytes}, http::{HeaderMap, Method, Request, Response}};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use serde_json::{Map, Value, json};
use std::{pin::Pin, sync::Arc, time::Instant};

const MAX_BODY: usize = 64 << 20;

fn invalid(m: impl Into<String>) -> AwsError {
    AwsError::new(400, "ValidationException", m)
}

fn json_ok(v: Value) -> Response<Body> {
    Response::builder().header("content-type", "application/json").body(Body::from(v.to_string())).unwrap()
}

fn id(prefix: &str) -> String {
    format!("{prefix}{}", &uuid::Uuid::new_v4().simple().to_string()[..22])
}

pub async fn handle(model: &Arc<Model>, req: Request<Body>) -> Response<Body> {
    route(model, req).await.unwrap_or_else(|e| e.json_response())
}

async fn route(model: &Arc<Model>, req: Request<Body>) -> Result<Response<Body>> {
    let (parts, body) = req.into_parts();
    let body = to_bytes(body, MAX_BODY).await.map_err(|_| invalid("The request body is too large"))?;
    let settings = model.settings();
    if settings.provider == Provider::Bedrock {
        return model.forward(&settings, &parts, body).await;
    }
    let path = parts.uri.path();
    if let Some(rest) = path.strip_prefix("/model/") {
        let (raw, op) = rest.rsplit_once('/').ok_or_else(|| invalid("The path is not valid"))?;
        let model_id = url_decode(raw).ok_or_else(|| invalid("The model ID is not valid"))?;
        if parts.method != Method::POST {
            return Err(AwsError::not_implemented("This Bedrock operation"));
        }
        let input: Value = serde_json::from_slice(&body).map_err(|_| invalid("The request body is not valid JSON"))?;
        return match op {
            "converse" => converse(model, settings, model_id, input).await,
            "converse-stream" => converse_stream(model, settings, model_id, input).await,
            "invoke" | "invoke-with-response-stream" => {
                if input.get("anthropic_version").is_none() {
                    return Err(AwsError::not_implemented("InvokeModel for models other than Anthropic's, including embeddings, "));
                }
                invoke(model, settings, model_id, input, op != "invoke").await
            }
            _ => Err(AwsError::not_implemented(format!("Bedrock {op}"))),
        };
    }
    if parts.method == Method::GET {
        if path == "/foundation-models" {
            let mut ids: Vec<String> = settings.model_map.keys().cloned().collect();
            let found = model.check(&settings.ollama_url).await;
            ids.extend(found["models"].as_array().into_iter().flatten().filter_map(|m| Some(format!("ollama.{}", m["name"].as_str()?))));
            return Ok(json_ok(json!({"modelSummaries": ids.iter().map(|i| summary(i)).collect::<Vec<_>>()})));
        }
        if let Some(raw) = path.strip_prefix("/foundation-models/") {
            return Ok(json_ok(json!({"modelDetails": summary(&url_decode(raw).unwrap_or_default())})));
        }
        if path == "/inference-profiles" {
            return Ok(json_ok(json!({"inferenceProfileSummaries": []})));
        }
    }
    Err(AwsError::not_implemented(format!("Bedrock {} {path}", parts.method)))
}

fn summary(id: &str) -> Value {
    json!({
        "modelArn": format!("arn:aws:bedrock:us-east-1::foundation-model/{id}"), "modelId": id, "modelName": id,
        "providerName": id.split('.').next().unwrap_or(""), "inputModalities": ["TEXT"], "outputModalities": ["TEXT"],
        "responseStreamingSupported": true, "customizationsSupported": [], "inferenceTypesSupported": ["ON_DEMAND"],
        "modelLifecycle": {"status": "ACTIVE"}
    })
}

/// Which local model stands in for a Bedrock model ID, inference profile or ARN.
fn local_model(s: &Settings, id: &str) -> Result<String> {
    let id = id.rsplit('/').next().unwrap_or(id);
    if let Some(name) = id.strip_prefix("ollama.") {
        return Ok(name.to_string());
    }
    // us.anthropic.claude... is the same model as anthropic.claude...
    let plain = id.split_once('.').filter(|(p, rest)| (p.len() == 2 || matches!(*p, "apac" | "global" | "us-gov")) && rest.contains('.')).map_or(id, |(_, r)| r);
    s.model_map.get(id).or_else(|| s.model_map.get(plain)).or(s.ollama_model.as_ref()).cloned()
        .ok_or_else(|| invalid("No local model has been chosen yet. Choose one on the Models page of the web interface."))
}

// ---- turning AWS requests into Ollama's format ----

/// Collects messages, remembering tool names because Ollama wants them with results.
#[derive(Default)]
struct Messages {
    out: Vec<Value>,
    tools: Map<String, Value>,
}

#[derive(Default)]
struct Turn {
    text: Vec<String>,
    thinking: Vec<String>,
    images: Vec<String>,
    calls: Vec<Value>,
}

impl Messages {
    fn tool_result(&mut self, id: &str, text: String) {
        self.out.push(json!({"role": "tool", "content": text, "tool_name": self.tools.get(id), "tool_call_id": id}));
    }
    fn turn(&mut self, role: &str, t: Turn) {
        if t.text.is_empty() && t.images.is_empty() && t.calls.is_empty() {
            return;
        }
        let mut m = json!({"role": role, "content": t.text.join("\n")});
        if !t.images.is_empty() {
            m["images"] = json!(t.images);
        }
        if !t.thinking.is_empty() {
            m["thinking"] = json!(t.thinking.join("\n"));
        }
        if !t.calls.is_empty() {
            m["tool_calls"] = json!(t.calls);
        }
        self.out.push(m);
    }
    fn call(&mut self, id: &str, name: &str, input: &Value) -> Value {
        self.tools.insert(id.into(), json!(name));
        json!({"id": id, "function": {"name": name, "arguments": input}})
    }
}

fn text_of(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

fn document(d: &Value) -> Result<String> {
    let name = text_of(&d["name"]);
    let format = d["format"].as_str().unwrap_or("txt");
    let text = if let Some(t) = d["source"]["text"].as_str() {
        t.to_string()
    } else if let (Some(b), "txt" | "md" | "csv" | "html") = (d["source"]["bytes"].as_str(), format) {
        STANDARD.decode(b).ok().and_then(|b| String::from_utf8(b).ok()).ok_or_else(|| invalid(format!("Document {name} is not valid text")))?
    } else {
        return Err(invalid(format!("Local models can only read text documents (txt, md, csv, html), not {format}")));
    };
    Ok(format!("<document name=\"{name}\">\n{text}\n</document>"))
}

fn from_converse(input: &Value) -> Result<Value> {
    let mut m = Messages::default();
    let system: Vec<&str> = input["system"].as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect();
    if !system.is_empty() {
        m.out.push(json!({"role": "system", "content": system.join("\n\n")}));
    }
    if input["guardrailConfig"].is_object() {
        return Err(AwsError::not_implemented("Bedrock guardrails"));
    }
    let messages = input["messages"].as_array().filter(|a| !a.is_empty()).ok_or_else(|| invalid("A conversation must have at least one message"))?;
    for msg in messages {
        let mut t = Turn::default();
        for block in msg["content"].as_array().into_iter().flatten() {
            let Some((kind, v)) = block.as_object().and_then(|o| o.iter().next()) else { continue };
            match kind.as_str() {
                "text" => t.text.push(text_of(v).into()),
                "image" => t.images.push(v["source"]["bytes"].as_str().ok_or_else(|| invalid("Images must be sent as bytes"))?.into()),
                "document" => t.text.push(document(v)?),
                "reasoningContent" => t.thinking.extend(v["reasoningText"]["text"].as_str().map(String::from)),
                "toolUse" => t.calls.push(m.call(text_of(&v["toolUseId"]), text_of(&v["name"]), &v["input"])),
                "toolResult" => {
                    let mut parts = vec![];
                    for c in v["content"].as_array().into_iter().flatten() {
                        if let Some(s) = c["text"].as_str() {
                            parts.push(s.to_string());
                        } else if c.get("json").is_some() {
                            parts.push(c["json"].to_string());
                        } else if c.get("document").is_some() {
                            parts.push(document(&c["document"])?);
                        } else if let Some(b) = c["image"]["source"]["bytes"].as_str() {
                            t.images.push(b.into());
                        } else {
                            return Err(invalid("This kind of tool result is not supported by local models"));
                        }
                    }
                    let prefix = if v["status"] == "error" { "Error: " } else { "" };
                    m.tool_result(text_of(&v["toolUseId"]), format!("{prefix}{}", parts.join("\n")));
                }
                "cachePoint" => {}
                other => return Err(invalid(format!("Content of type {other} is not supported by local models"))),
            }
        }
        m.turn(msg["role"].as_str().unwrap_or("user"), t);
    }
    let c = &input["inferenceConfig"];
    let tools = input["toolConfig"]["tools"].as_array().into_iter().flatten().filter_map(|t| {
        let s = t.get("toolSpec")?;
        Some(tool(&s["name"], &s["description"], &s["inputSchema"]["json"]))
    });
    let choice = &input["toolConfig"]["toolChoice"];
    let must = if choice.get("any").is_some() { Some("") } else { choice["tool"]["name"].as_str() };
    let extra = &input["additionalModelRequestFields"];
    let think = ["thinking", "reasoning_config"].iter().any(|k| matches!(extra[k]["type"].as_str(), Some("enabled" | "adaptive")));
    let schema = input["outputConfig"]["textFormat"]["structure"]["jsonSchema"]["schema"].as_str().and_then(|s| serde_json::from_str(s).ok());
    Ok(request(m, tools.collect(), must, think, schema, [&c["maxTokens"], &c["temperature"], &c["topP"], &Value::Null, &c["stopSequences"]]))
}

fn from_anthropic(input: &Value) -> Result<Value> {
    fn blocks(v: &Value) -> Vec<Value> {
        match v {
            Value::String(s) => vec![json!({"type": "text", "text": s})],
            Value::Array(a) => a.clone(),
            _ => vec![],
        }
    }
    let mut m = Messages::default();
    let system: Vec<String> = blocks(&input["system"]).iter().map(|b| text_of(&b["text"]).to_string()).collect();
    if !system.is_empty() {
        m.out.push(json!({"role": "system", "content": system.join("\n\n")}));
    }
    let messages = input["messages"].as_array().filter(|a| !a.is_empty()).ok_or_else(|| invalid("messages: at least one message is required"))?;
    if !input["max_tokens"].is_u64() {
        return Err(invalid("max_tokens: Field required"));
    }
    for msg in messages {
        let mut t = Turn::default();
        for b in blocks(&msg["content"]) {
            match text_of(&b["type"]) {
                "text" => t.text.push(text_of(&b["text"]).into()),
                "image" => t.images.push(b["source"]["data"].as_str().ok_or_else(|| invalid("Images must be sent as base64"))?.into()),
                "thinking" => t.thinking.push(text_of(&b["thinking"]).into()),
                "redacted_thinking" => {}
                "tool_use" => t.calls.push(m.call(text_of(&b["id"]), text_of(&b["name"]), &b["input"])),
                "tool_result" => {
                    let mut parts = vec![];
                    for c in blocks(&b["content"]) {
                        match (c["text"].as_str(), c["source"]["data"].as_str()) {
                            (Some(s), _) => parts.push(s.to_string()),
                            (_, Some(d)) => t.images.push(d.into()),
                            _ => return Err(invalid("This kind of tool result is not supported by local models")),
                        }
                    }
                    let prefix = if b["is_error"] == true { "Error: " } else { "" };
                    m.tool_result(text_of(&b["tool_use_id"]), format!("{prefix}{}", parts.join("\n")));
                }
                other => return Err(invalid(format!("Content of type {other} is not supported by local models"))),
            }
        }
        m.turn(msg["role"].as_str().unwrap_or("user"), t);
    }
    let tools = input["tools"].as_array().into_iter().flatten().map(|t| tool(&t["name"], &t["description"], &t["input_schema"])).collect();
    let must = match input["tool_choice"]["type"].as_str() {
        Some("any") => Some(""),
        Some("tool") => input["tool_choice"]["name"].as_str(),
        _ => None,
    };
    let think = matches!(input["thinking"]["type"].as_str(), Some("enabled" | "adaptive"));
    Ok(request(m, tools, must, think, None, [&input["max_tokens"], &input["temperature"], &input["top_p"], &input["top_k"], &input["stop_sequences"]]))
}

fn tool(name: &Value, description: &Value, schema: &Value) -> Value {
    json!({"type": "function", "function": {"name": name, "description": text_of(description), "parameters": schema}})
}

fn request(mut m: Messages, mut tools: Vec<Value>, must: Option<&str>, think: bool, schema: Option<Value>, options: [&Value; 5]) -> Value {
    // Ollama cannot force a tool call, so ask for it, and offer only the wanted tool.
    if let Some(name) = must {
        if !name.is_empty() {
            tools.retain(|t| t["function"]["name"] == name);
        }
        m.out.push(json!({"role": "system", "content": "You must answer by calling one of the provided tools."}));
    }
    let mut opts = Map::new();
    for (key, v) in ["num_predict", "temperature", "top_p", "top_k", "stop"].into_iter().zip(options) {
        if !v.is_null() {
            opts.insert(key.into(), v.clone());
        }
    }
    let mut r = json!({"messages": m.out, "stream": true, "think": think, "options": opts});
    if !tools.is_empty() {
        r["tools"] = json!(tools);
    }
    if let Some(s) = schema {
        r["format"] = s;
    }
    r
}

// ---- reading Ollama's answer ----

#[derive(Debug, Clone, PartialEq)]
enum Piece {
    Thinking(String),
    Text(String),
    Tool { id: String, name: String, input: Value },
    Done { reason: &'static str, input: u64, output: u64 },
}

type Pieces = Pin<Box<dyn Stream<Item = std::result::Result<Piece, String>> + Send>>;

/// Splits a stream of bytes into Ollama's one-JSON-object-per-line messages.
fn pieces(bytes: impl Stream<Item = std::result::Result<Bytes, String>> + Send + 'static) -> Pieces {
    struct St<S> {
        bytes: S,
        buf: Vec<u8>,
        tools: bool,
        done: bool,
    }
    let st = St { bytes: Box::pin(bytes), buf: vec![], tools: false, done: false };
    Box::pin(
        stream::unfold(st, |mut st| async move {
            loop {
                if st.done {
                    return None;
                }
                if let Some(i) = st.buf.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = st.buf.drain(..=i).collect();
                    let Ok(v) = serde_json::from_slice::<Value>(&line) else { continue };
                    let mut out = vec![];
                    if let Some(e) = v["error"].as_str() {
                        st.done = true;
                        return Some((vec![Err(e.to_string())], st));
                    }
                    let msg = &v["message"];
                    if let Some(t) = msg["thinking"].as_str().filter(|t| !t.is_empty()) {
                        out.push(Ok(Piece::Thinking(t.into())));
                    }
                    if let Some(t) = msg["content"].as_str().filter(|t| !t.is_empty()) {
                        out.push(Ok(Piece::Text(t.into())));
                    }
                    for c in msg["tool_calls"].as_array().into_iter().flatten() {
                        st.tools = true;
                        let f = &c["function"];
                        out.push(Ok(Piece::Tool { id: id("tooluse_"), name: text_of(&f["name"]).into(), input: f["arguments"].clone() }));
                    }
                    if v["done"] == true {
                        st.done = true;
                        let reason = if st.tools { "tool_use" } else if v["done_reason"] == "length" { "max_tokens" } else { "end_turn" };
                        let n = |k: &str| v[k].as_u64().unwrap_or(0);
                        out.push(Ok(Piece::Done { reason, input: n("prompt_eval_count"), output: n("eval_count") }));
                    }
                    return Some((out, st));
                }
                match st.bytes.next().await {
                    Some(Ok(b)) => st.buf.extend_from_slice(&b),
                    Some(Err(e)) => {
                        st.done = true;
                        return Some((vec![Err(e)], st));
                    }
                    None if st.buf.is_empty() => {
                        st.done = true;
                        return Some((vec![Err("Ollama stopped before finishing its answer".into())], st));
                    }
                    None => st.buf.push(b'\n'),
                }
            }
        })
        .flat_map(stream::iter),
    )
}

/// Sends the request and notes the outcome for the web interface.
async fn ask(model: &Arc<Model>, s: &Settings, model_id: &str, mut body: Value) -> Result<Pieces> {
    let started = Instant::now();
    let local = local_model(s, model_id)?;
    body["model"] = json!(local);
    body["options"]["num_ctx"] = json!(s.ollama_context);
    let mut call = Call { at: iso(now_ms()), model_id: model_id.into(), answered_by: local, input_tokens: 0, output_tokens: 0, ms: 0, error: None };
    let res = match model.chat(s, &body).await {
        Ok(r) => r,
        Err(e) => {
            call.error = Some(e.message.clone());
            call.ms = started.elapsed().as_millis() as u64;
            model.record(call);
            return Err(e);
        }
    };
    let model = model.clone();
    let bytes = res.bytes_stream().map(|b| b.map_err(|e| format!("The connection to Ollama broke: {e}")));
    Ok(Box::pin(pieces(bytes).inspect(move |p| {
        match p {
            Ok(Piece::Done { input, output, .. }) => (call.input_tokens, call.output_tokens) = (*input, *output),
            Err(e) => call.error = Some(e.clone()),
            _ => return,
        }
        call.ms = started.elapsed().as_millis() as u64;
        model.record(call.clone());
    })))
}

struct Answer {
    thinking: String,
    text: String,
    tools: Vec<(String, String, Value)>,
    reason: &'static str,
    input: u64,
    output: u64,
}

async fn collect(mut p: Pieces) -> Result<Answer> {
    let mut a = Answer { thinking: String::new(), text: String::new(), tools: vec![], reason: "end_turn", input: 0, output: 0 };
    while let Some(x) = p.next().await {
        match x.map_err(|e| AwsError::new(424, "ModelErrorException", e))? {
            Piece::Thinking(t) => a.thinking += &t,
            Piece::Text(t) => a.text += &t,
            Piece::Tool { id, name, input } => a.tools.push((id, name, input)),
            Piece::Done { reason, input, output } => (a.reason, a.input, a.output) = (reason, input, output),
        }
    }
    Ok(a)
}

async fn converse(model: &Arc<Model>, s: Settings, model_id: String, input: Value) -> Result<Response<Body>> {
    let started = Instant::now();
    let a = collect(ask(model, &s, &model_id, from_converse(&input)?).await?).await?;
    let mut content = vec![];
    if !a.thinking.is_empty() {
        content.push(json!({"reasoningContent": {"reasoningText": {"text": a.thinking}}}));
    }
    if !a.text.is_empty() || a.tools.is_empty() {
        content.push(json!({"text": a.text}));
    }
    content.extend(a.tools.into_iter().map(|(id, name, input)| json!({"toolUse": {"toolUseId": id, "name": name, "input": input}})));
    Ok(json_ok(json!({
        "output": {"message": {"role": "assistant", "content": content}}, "stopReason": a.reason,
        "usage": {"inputTokens": a.input, "outputTokens": a.output, "totalTokens": a.input + a.output},
        "metrics": {"latencyMs": started.elapsed().as_millis() as u64}
    })))
}

/// Tracks which content block is open while turning pieces into stream events.
struct Blocks {
    index: i64,
    open: &'static str,
}

fn event_response(frames: impl Stream<Item = Bytes> + Send + 'static, kind_header: Option<&str>) -> Response<Body> {
    let mut r = Response::builder().header("content-type", "application/vnd.amazon.eventstream");
    if let Some(k) = kind_header {
        r = r.header("x-amzn-bedrock-content-type", k);
    }
    r.body(Body::from_stream(frames.map(Ok::<_, std::convert::Infallible>))).unwrap()
}

async fn converse_stream(model: &Arc<Model>, s: Settings, model_id: String, input: Value) -> Result<Response<Body>> {
    let started = Instant::now();
    let p = ask(model, &s, &model_id, from_converse(&input)?).await?;
    let mut b = Blocks { index: -1, open: "" };
    let events = p.flat_map(move |piece| {
        let mut out = vec![];
        let kind = match &piece {
            Ok(Piece::Thinking(_)) => "thinking",
            Ok(Piece::Text(_)) => "text",
            _ => "",
        };
        if !b.open.is_empty() && b.open != kind {
            out.push(event("contentBlockStop", &json!({"contentBlockIndex": b.index})));
            b.open = "";
        }
        if !kind.is_empty() && b.open.is_empty() {
            b.index += 1;
            b.open = kind;
        }
        match piece {
            Ok(Piece::Thinking(t)) => out.push(event("contentBlockDelta", &json!({"contentBlockIndex": b.index, "delta": {"reasoningContent": {"text": t}}}))),
            Ok(Piece::Text(t)) => out.push(event("contentBlockDelta", &json!({"contentBlockIndex": b.index, "delta": {"text": t}}))),
            Ok(Piece::Tool { id, name, input }) => {
                b.index += 1;
                out.push(event("contentBlockStart", &json!({"contentBlockIndex": b.index, "start": {"toolUse": {"toolUseId": id, "name": name}}})));
                out.push(event("contentBlockDelta", &json!({"contentBlockIndex": b.index, "delta": {"toolUse": {"input": input.to_string()}}})));
                out.push(event("contentBlockStop", &json!({"contentBlockIndex": b.index})));
            }
            Ok(Piece::Done { reason, input, output }) => {
                out.push(event("messageStop", &json!({"stopReason": reason})));
                out.push(event("metadata", &json!({
                    "usage": {"inputTokens": input, "outputTokens": output, "totalTokens": input + output},
                    "metrics": {"latencyMs": started.elapsed().as_millis() as u64}
                })));
            }
            Err(e) => out.push(exception("modelStreamErrorException", &e)),
        }
        stream::iter(out)
    });
    let first = event("messageStart", &json!({"role": "assistant"}));
    Ok(event_response(stream::once(async { first }).chain(events), None))
}

async fn invoke(model: &Arc<Model>, s: Settings, model_id: String, input: Value, streaming: bool) -> Result<Response<Body>> {
    let p = ask(model, &s, &model_id, from_anthropic(&input)?).await?;
    let message = |content: Vec<Value>, reason: Value, i: u64, o: u64| {
        json!({"id": id("msg_bdrk_"), "type": "message", "role": "assistant", "model": model_id, "content": content,
            "stop_reason": reason, "stop_sequence": null, "usage": {"input_tokens": i, "output_tokens": o}})
    };
    if !streaming {
        let a = collect(p).await?;
        let mut content = vec![];
        if !a.thinking.is_empty() {
            content.push(json!({"type": "thinking", "thinking": a.thinking, "signature": ""}));
        }
        if !a.text.is_empty() {
            content.push(json!({"type": "text", "text": a.text}));
        }
        content.extend(a.tools.into_iter().map(|(id, name, input)| json!({"type": "tool_use", "id": id, "name": name, "input": input})));
        return Ok(json_ok(message(content, json!(a.reason), a.input, a.output)));
    }
    let chunk = |v: Value| event("chunk", &json!({"bytes": STANDARD.encode(v.to_string())}));
    let first = chunk(json!({"type": "message_start", "message": message(vec![], Value::Null, 0, 0)}));
    let mut b = Blocks { index: -1, open: "" };
    let events = p.flat_map(move |piece| {
        let mut out = vec![];
        let kind = match &piece {
            Ok(Piece::Thinking(_)) => "thinking",
            Ok(Piece::Text(_)) => "text",
            _ => "",
        };
        if !b.open.is_empty() && b.open != kind {
            out.push(chunk(json!({"type": "content_block_stop", "index": b.index})));
            b.open = "";
        }
        if !kind.is_empty() && b.open.is_empty() {
            b.index += 1;
            b.open = kind;
            out.push(chunk(json!({"type": "content_block_start", "index": b.index, "content_block": {"type": kind, kind: ""}})));
        }
        let mut delta = |d: Value| out.push(chunk(json!({"type": "content_block_delta", "index": b.index, "delta": d})));
        match piece {
            Ok(Piece::Thinking(t)) => delta(json!({"type": "thinking_delta", "thinking": t})),
            Ok(Piece::Text(t)) => delta(json!({"type": "text_delta", "text": t})),
            Ok(Piece::Tool { id, name, input }) => {
                b.index += 1;
                out.push(chunk(json!({"type": "content_block_start", "index": b.index, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}})));
                out.push(chunk(json!({"type": "content_block_delta", "index": b.index, "delta": {"type": "input_json_delta", "partial_json": input.to_string()}})));
                out.push(chunk(json!({"type": "content_block_stop", "index": b.index})));
            }
            Ok(Piece::Done { reason, input, output }) => {
                out.push(chunk(json!({"type": "message_delta", "delta": {"stop_reason": reason, "stop_sequence": null}, "usage": {"input_tokens": input, "output_tokens": output}})));
                out.push(chunk(json!({"type": "message_stop"})));
            }
            Err(e) => out.push(exception("modelStreamErrorException", &e)),
        }
        stream::iter(out)
    });
    Ok(event_response(stream::once(async { first }).chain(events), Some("application/json")))
}

/// Headers that belong to the call itself rather than to the connection or its signature.
pub fn forwardable(h: &HeaderMap) -> impl Iterator<Item = (&str, &str)> {
    h.iter().filter_map(|(k, v)| {
        let k = k.as_str();
        (matches!(k, "content-type" | "accept") || k.starts_with("x-amzn-bedrock-")).then_some((k, v.to_str().ok()?))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_local_model() {
        let mut s = Settings { ollama_model: Some("default:1".into()), ..Default::default() };
        s.model_map.insert("anthropic.claude-x-v1:0".into(), "big:1".into());
        let f = |id| local_model(&s, id).unwrap();
        assert_eq!(f("anthropic.claude-x-v1:0"), "big:1");
        assert_eq!(f("us.anthropic.claude-x-v1:0"), "big:1");
        assert_eq!(f("arn:aws:bedrock:us-east-1:1:inference-profile/global.anthropic.claude-x-v1:0"), "big:1");
        assert_eq!(f("amazon.nova-lite-v1:0"), "default:1");
        assert_eq!(f("ollama.qwen3:8b"), "qwen3:8b");
        assert!(local_model(&Settings::default(), "x").is_err());
    }

    #[test]
    fn tool_results_become_tool_messages() {
        let v = from_converse(&json!({"messages": [
            {"role": "user", "content": [{"text": "hi"}]},
            {"role": "assistant", "content": [{"toolUse": {"toolUseId": "t1", "name": "f", "input": {"a": 1}}}]},
            {"role": "user", "content": [{"toolResult": {"toolUseId": "t1", "status": "error", "content": [{"json": {"b": 2}}]}}, {"text": "go on"}]}
        ]})).unwrap();
        let m = v["messages"].as_array().unwrap();
        assert_eq!(m[2], json!({"role": "tool", "content": "Error: {\"b\":2}", "tool_name": "f", "tool_call_id": "t1"}));
        assert_eq!(m[3]["content"], "go on");
    }

    #[tokio::test]
    async fn reads_lines_split_anywhere() {
        let raw = "{\"message\":{\"content\":\"h\u{e9}\"}}\n{\"message\":{\"content\":\"\"},\"done\":true,\"done_reason\":\"length\",\"eval_count\":2}\n".as_bytes();
        for n in 1..raw.len() {
            let parts: Vec<_> = raw.chunks(n).map(|c| Ok(Bytes::copy_from_slice(c))).collect();
            let got: Vec<_> = pieces(stream::iter(parts)).map(|p| p.unwrap()).collect().await;
            assert_eq!(got, vec![Piece::Text("h\u{e9}".into()), Piece::Done { reason: "max_tokens", input: 0, output: 2 }]);
        }
        let cut: Vec<_> = pieces(stream::iter(vec![Ok(Bytes::from_static(b"{\"message\":{\"content\":\"a\"}}\n"))])).collect().await;
        assert!(cut[1].is_err());
    }
}
