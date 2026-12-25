//! Which model answers Bedrock calls: local Ollama, or real Bedrock if chosen.
use crate::error::{AwsError, Result as AwsResult};
use aws_credential_types::provider::ProvideCredentials;
use axum::{body::Body, http::{Response, request::Parts}};
use bytes::Bytes;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::{BTreeMap, VecDeque}, io, path::{Path, PathBuf}, sync::{Mutex, RwLock}, time::{Duration, Instant, SystemTime}};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Ollama,
    Bedrock,
}

/// AWS keys are never kept here, only the name of the profile that has them.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub provider: Provider,
    #[serde(default = "default_url")]
    pub ollama_url: String,
    #[serde(default)]
    pub ollama_model: Option<String>,
    /// Bedrock model IDs that should use a particular Ollama model instead of the default.
    #[serde(default)]
    pub model_map: BTreeMap<String, String>,
    /// Ollama cuts off anything beyond this many tokens without saying so.
    #[serde(default = "default_context")]
    pub ollama_context: u32,
    #[serde(default)]
    pub aws_profile: Option<String>,
    #[serde(default)]
    pub aws_region: Option<String>,
}

fn default_url() -> String {
    "http://localhost:11434".into()
}

fn default_context() -> u32 {
    16_384
}

impl Default for Settings {
    fn default() -> Self {
        Self { provider: Provider::Ollama, ollama_url: default_url(), ollama_model: None, model_map: BTreeMap::new(), ollama_context: default_context(), aws_profile: None, aws_region: None }
    }
}

/// One model call, for the web interface.
#[derive(Clone, Serialize)]
pub struct Call {
    pub at: String,
    pub model_id: String,
    pub answered_by: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub ms: u64,
    pub error: Option<String>,
}

pub struct Model {
    calls: Mutex<VecDeque<Call>>,
    file: PathBuf,
    settings: RwLock<Settings>,
    http: reqwest::Client,
    pub in_container: bool,
}

/// Inside a container, localhost is the container itself, so reach for the host.
fn reachable(url: &str, in_container: bool) -> Result<Url, String> {
    let mut u = crate::util::reach(url, in_container).map_err(|e| format!("{e}; try http://localhost:11434"))?;
    if !u.path().ends_with('/') {
        u.set_path(&format!("{}/", u.path()));
    }
    Ok(u)
}

fn explain(e: reqwest::Error, url: &Url) -> String {
    if e.is_timeout() {
        format!("{url} did not answer in time")
    } else if e.is_connect() {
        format!("Nothing is answering at {url}. Is Ollama running?")
    } else if e.is_decode() {
        format!("{url} answered, but not like Ollama does")
    } else {
        match e.status() {
            Some(s) => format!("{url} answered with HTTP {s}"),
            None => format!("Could not talk to {url}: {e}"),
        }
    }
}

impl Model {
    pub fn open(data_dir: &Path) -> io::Result<Model> {
        let file = data_dir.join("model.json");
        let settings = match std::fs::read(&file) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| io::Error::other(format!("{}: {e}", file.display())))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Settings::default(),
            Err(e) => return Err(e),
        };
        let http = reqwest::Client::builder().no_proxy().build().map_err(io::Error::other)?;
        Ok(Model { calls: Mutex::default(), file, settings: RwLock::new(settings), http, in_container: Path::new("/.dockerenv").exists() })
    }

    pub fn settings(&self) -> Settings {
        self.settings.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn save(&self, s: Settings) -> Result<(), String> {
        reachable(&s.ollama_url, false)?;
        if !(1024..=1_048_576).contains(&s.ollama_context) {
            return Err("The context size must be between 1024 and 1048576 tokens".into());
        }
        let mut current = self.settings.write().unwrap_or_else(|e| e.into_inner());
        let tmp = self.file.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&s).unwrap())
            .and_then(|_| std::fs::rename(&tmp, &self.file))
            .map_err(|e| e.to_string())?;
        *current = s;
        Ok(())
    }

    pub fn record(&self, call: Call) {
        let mut calls = self.calls.lock().unwrap_or_else(|e| e.into_inner());
        calls.push_front(call);
        calls.truncate(100);
    }

    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect()
    }

    /// Starts a chat with Ollama and returns once it has accepted the request.
    pub async fn chat(&self, s: &Settings, body: &Value) -> AwsResult<reqwest::Response> {
        let unavailable = |m: String| AwsError::new(503, "ServiceUnavailableException", m);
        let base = reachable(&s.ollama_url, self.in_container).map_err(unavailable)?;
        let send = self.http.post(base.join("api/chat").unwrap()).json(body).send();
        let res = send.await.map_err(|e| unavailable(explain(e, &base)))?;
        if res.status().is_success() {
            return Ok(res);
        }
        let status = res.status().as_u16();
        let text = res.text().await.unwrap_or_default();
        let message = serde_json::from_str::<Value>(&text).ok().and_then(|v| v["error"].as_str().map(String::from)).unwrap_or(text);
        Err(match status {
            404 => AwsError::new(404, "ResourceNotFoundException", format!("Ollama: {message}. Install it with: ollama pull {}", body["model"].as_str().unwrap_or(""))),
            400 => AwsError::new(400, "ValidationException", format!("Ollama: {message}")),
            _ => AwsError::new(424, "ModelErrorException", format!("Ollama: {message}")),
        })
    }

    /// Signs a request with the chosen AWS profile and sends it to real Bedrock.
    pub async fn forward(&self, s: &Settings, parts: &Parts, body: Bytes) -> AwsResult<Response<Body>> {
        use aws_sigv4::{http_request::{SignableBody, SignableRequest, SigningSettings, sign}, sign::v4};
        let started = Instant::now();
        let denied = |m: String| AwsError::new(403, "AccessDeniedException", m);
        let profile = s.aws_profile.as_deref().unwrap_or("default");
        let region = s.aws_region.as_deref().unwrap_or("us-east-1");
        let config = aws_config::provider_config::ProviderConfig::with_default_region().await;
        let credentials = aws_config::profile::ProfileFileCredentialsProvider::builder()
            .configure(&config)
            .profile_name(profile)
            .build()
            .provide_credentials()
            .await
            .map_err(|e| {
                let cause = std::error::Error::source(&e).map(|c| format!(" ({c})")).unwrap_or_default();
                denied(format!("Could not sign in to AWS with the profile '{profile}'{cause}. If it uses SSO, run: aws sso login --profile {profile}"))
            })?;
        let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
        let service = if path.starts_with("/model/") { "bedrock-runtime" } else { "bedrock" };
        // A different address is useful for private endpoints, and for tests.
        let base = std::env::var("STUNTSTACK_BEDROCK_ENDPOINT").unwrap_or(format!("https://{service}.{region}.amazonaws.com"));
        let url = format!("{}{path}", base.trim_end_matches('/'));
        let identity = credentials.into();
        let params = v4::SigningParams::builder()
            .identity(&identity)
            .region(region)
            .name("bedrock")
            .time(SystemTime::now())
            .settings(SigningSettings::default())
            .build()
            .map_err(|e| denied(e.to_string()))?
            .into();
        let headers: Vec<(&str, &str)> = crate::bedrock::forwardable(&parts.headers).collect();
        let signable = SignableRequest::new(parts.method.as_str(), &url, headers.iter().copied(), SignableBody::Bytes(&body)).map_err(|e| denied(e.to_string()))?;
        let (instructions, _) = sign(signable, &params).map_err(|e| denied(e.to_string()))?.into_parts();
        let mut req = self.http.request(parts.method.clone(), &url).body(body);
        for (k, v) in headers.into_iter().chain(instructions.headers()) {
            req = req.header(k, v);
        }
        let res = req.send().await.map_err(|e| AwsError::new(503, "ServiceUnavailableException", format!("Could not reach AWS Bedrock in {region}: {e}")))?;
        let status = res.status();
        if let Some(model_id) = path.strip_prefix("/model/").and_then(|p| p.rsplit_once('/')) {
            self.record(Call {
                at: crate::util::iso(crate::util::now_ms()),
                model_id: crate::util::url_decode(model_id.0).unwrap_or_default(),
                answered_by: format!("AWS Bedrock ({region})"),
                input_tokens: 0,
                output_tokens: 0,
                ms: started.elapsed().as_millis() as u64,
                error: (!status.is_success()).then(|| format!("HTTP {status}")),
            });
        }
        let mut out = Response::builder().status(status);
        for (k, v) in res.headers() {
            if k == "content-type" || k.as_str().starts_with("x-amzn-") {
                out = out.header(k, v);
            }
        }
        Ok(out.body(Body::from_stream(res.bytes_stream())).unwrap())
    }

    async fn get(&self, base: &Url, path: &str) -> Result<Value, String> {
        let send = self.http.get(base.join(path).unwrap()).timeout(Duration::from_secs(5)).send();
        let res = send.await.and_then(|r| r.error_for_status()).map_err(|e| explain(e, base))?;
        res.json().await.map_err(|e| explain(e, base))
    }

    /// Is Ollama alive at this address, and what does it have installed?
    pub async fn check(&self, url: &str) -> Value {
        let run = async {
            let base = reachable(url, self.in_container)?;
            let version = self.get(&base, "api/version").await?;
            let tags = self.get(&base, "api/tags").await?;
            let (Some(v), Some(models)) = (version["version"].as_str(), tags["models"].as_array()) else {
                return Err(format!("{base} answered, but not like Ollama does"));
            };
            let models: Vec<_> = models.iter().map(|m| json!({"name": m["name"], "size": m["size"]})).collect();
            Ok(json!({"ok": true, "version": v, "models": models}))
        };
        run.await.unwrap_or_else(|e: String| json!({"ok": false, "error": e}))
    }

    /// The installed model that turns text into numbers, if Ollama is in use and has one.
    pub async fn embedder(&self) -> Option<String> {
        let s = self.settings();
        if s.provider != Provider::Ollama {
            return None;
        }
        let tags = self.get(&reachable(&s.ollama_url, self.in_container).ok()?, "api/tags").await.ok()?;
        tags["models"].as_array()?.iter().filter_map(|m| m["name"].as_str()).find(|n| n.contains("embed") || n.contains("bge-") || n.contains("minilm")).map(String::from)
    }
    /// How alike a query and each text are, by meaning where that is possible and by words otherwise.
    pub async fn alike(&self, query: &str, texts: &[String]) -> Vec<f64> {
        let mut all = vec![query.to_string()];
        all.extend_from_slice(texts);
        if !texts.is_empty() && let Some(name) = self.embedder().await && let Some(v) = self.embed(&name, &all).await {
            return v[1..].iter().map(|x| crate::similar::cosine(&v[0], x)).collect();
        }
        crate::similar::scores(query, texts)
    }
    pub async fn embed(&self, model: &str, texts: &[String]) -> Option<Vec<Vec<f64>>> {
        let base = reachable(&self.settings().ollama_url, self.in_container).ok()?;
        let r = self.http.post(base.join("api/embed").ok()?).json(&json!({"model": model, "input": texts})).timeout(Duration::from_secs(60)).send().await.ok()?;
        let v: Value = r.json().await.ok()?;
        let all: Vec<Vec<f64>> = v["embeddings"].as_array()?.iter().map(|e| e.as_array().into_iter().flatten().filter_map(Value::as_f64).collect()).collect();
        (all.len() == texts.len()).then_some(all)
    }

    /// Asks a model to use a tool, since agents cannot work without that.
    pub async fn test(&self, url: &str, model: &str) -> Value {
        let started = Instant::now();
        let run = async {
            let base = reachable(url, self.in_container)?;
            let body = json!({
                "model": model, "stream": false,
                "messages": [{"role": "user", "content": "What is the weather in Paris? Use the tool."}],
                "tools": [{"type": "function", "function": {
                    "name": "get_weather", "description": "Get the current weather for a city",
                    "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}
                }}]
            });
            // The first call also loads the model, which can take a while.
            let send = self.http.post(base.join("api/chat").unwrap()).json(&body).timeout(Duration::from_secs(180)).send();
            let res = send.await.map_err(|e| explain(e, &base))?;
            let status = res.status();
            let v: Value = res.json().await.map_err(|e| explain(e, &base))?;
            if !status.is_success() {
                return Err(v["error"].as_str().unwrap_or("Ollama returned an error").to_string());
            }
            let used = v["message"]["tool_calls"].as_array().is_some_and(|c| c.iter().any(|c| c["function"]["name"] == "get_weather"));
            Ok(json!({"ok": true, "tool_call": used}))
        };
        let mut out = run.await.unwrap_or_else(|e: String| json!({"ok": false, "error": e}));
        out["ms"] = json!(started.elapsed().as_millis() as u64);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn addresses() {
        let to = |u, c| reachable(u, c).map(|u| u.to_string());
        assert_eq!(to("http://localhost:11434", false).unwrap(), "http://localhost:11434/");
        assert_eq!(to("http://127.0.0.1:11434/", true).unwrap(), "http://host.docker.internal:11434/");
        assert_eq!(to("https://gpu.lan/ollama", true).unwrap(), "https://gpu.lan/ollama/");
        assert!(to("localhost:11434", false).is_err());
        assert!(to("", false).is_err());
    }
}
