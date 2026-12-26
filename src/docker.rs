//! The few Docker Engine calls needed to run other people's containers.
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::path::PathBuf;

pub struct Docker {
    client: Option<Client>,
}

pub type Result<T> = std::result::Result<T, String>;

fn socket() -> Option<PathBuf> {
    if let Ok(h) = std::env::var("DOCKER_HOST") {
        return h.strip_prefix("unix://").map(PathBuf::from);
    }
    let home = std::env::var("HOME").unwrap_or_default();
    ["/var/run/docker.sock".into(), format!("{home}/.docker/run/docker.sock"), format!("{home}/.colima/default/docker.sock")]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
}

/// Docker sends container output in frames: one byte for the stream, three spare, four for the length.
fn unframe(mut b: &[u8]) -> String {
    let mut out = vec![];
    while b.len() >= 8 {
        let n = u32::from_be_bytes([b[4], b[5], b[6], b[7]]) as usize;
        let end = (8 + n).min(b.len());
        out.extend_from_slice(&b[8..end]);
        b = &b[end..];
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl Docker {
    pub fn new() -> Docker {
        Docker { client: socket().and_then(|s| Client::builder().unix_socket(s).no_proxy().build().ok()) }
    }

    async fn send(&self, method: Method, path: &str, body: Option<Value>) -> Result<(StatusCode, bytes::Bytes)> {
        let Some(client) = &self.client else {
            return Err("Docker was not found. Agents, functions and tasks run as containers, so Docker has to be running.".into());
        };
        let mut req = client.request(method, format!("http://docker{path}"));
        if let Some(b) = body {
            req = req.json(&b);
        }
        let res = req.send().await.map_err(|_| "Docker is not answering. Is it running?".to_string())?;
        let status = res.status();
        Ok((status, res.bytes().await.map_err(|e| e.to_string())?))
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        let (status, bytes) = self.send(method, path, body).await?;
        let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if status.is_success() || status == StatusCode::NOT_MODIFIED {
            return Ok(v);
        }
        Err(v["message"].as_str().unwrap_or("Docker returned an error").to_string())
    }

    /// Makes sure an image is on this computer, downloading it if necessary.
    pub async fn ensure_image(&self, image: &str) -> Result<()> {
        let (status, _) = self.send(Method::GET, &format!("/images/{image}/json"), None).await?;
        if status.is_success() {
            return Ok(());
        }
        let has_tag = image.contains('@') || image.rsplit('/').next().is_some_and(|n| n.contains(':'));
        let full = if has_tag { image.to_string() } else { format!("{image}:latest") };
        let path = format!("/images/create?fromImage={}", crate::util::url_encode(&full));
        let (status, body) = self.send(Method::POST, &path, None).await?;
        let lines: Vec<Value> = body.split(|b| *b == b'\n').filter_map(|l| serde_json::from_slice(l).ok()).collect();
        let error = lines.iter().find_map(|l| l["error"].as_str().or(l["message"].as_str()));
        if !status.is_success() || error.is_some() {
            return Err(format!(
                "The image {image} is not on this computer and could not be downloaded: {}. If it is your own, build it first with: docker build -t {image} .",
                error.unwrap_or("unknown error").trim_end_matches('.')
            ));
        }
        Ok(())
    }

    /// Like `ensure_image`, but also makes sure the image is for this kind of processor.
    pub async fn ensure_platform(&self, image: &str, arch: Option<&str>) -> Result<()> {
        self.ensure_image(image).await?;
        let Some(arch) = arch else { return Ok(()) };
        let has = self.call(Method::GET, &format!("/images/{image}/json"), None).await?;
        if has["Architecture"] == arch {
            return Ok(());
        }
        let (status, body) = self.send(Method::POST, &format!("/images/create?fromImage={}&platform=linux/{arch}", crate::util::url_encode(image)), None).await?;
        if !status.is_success() || String::from_utf8_lossy(&body).contains("\"error\"") {
            return Err(format!("The image {image} is for {}, but the function asks for {arch}", has["Architecture"].as_str().unwrap_or("another processor")));
        }
        Ok(())
    }

    pub async fn has_image(&self, image: &str) -> Result<bool> {
        Ok(self.send(Method::GET, &format!("/images/{image}/json"), None).await?.0.is_success())
    }
    /// Downloads an image, for a certain kind of processor if that matters.
    pub async fn pull(&self, image: &str, arch: Option<&str>) -> Result<()> {
        if arch.is_none() {
            return self.ensure_image(image).await;
        }
        self.ensure_platform_or_pull(image, arch.unwrap()).await
    }
    /// Whether Docker runs in a virtual machine that is not this computer. Its own "localhost" is not ours then.
    pub async fn apart(&self) -> bool {
        let ask = tokio::time::timeout(std::time::Duration::from_secs(2), self.call(Method::GET, "/info", None));
        match ask.await { Ok(Ok(v)) => v["OperatingSystem"] == "Docker Desktop", _ => cfg!(target_os = "macos") }
    }
    /// Downloads an image again if it changed.
    pub async fn refresh(&self, image: &str, arch: Option<&str>) -> Result<()> {
        let (status, body) = self.send(Method::POST, &format!("/images/create?fromImage={}{}", crate::util::url_encode(image), arch.map_or(String::new(), |a| format!("&platform=linux/{a}"))), None).await?;
        let error = body.split(|b| *b == b'\n').filter_map(|l| serde_json::from_slice::<Value>(l).ok()).find_map(|l| l["error"].as_str().or(l["message"].as_str()).map(String::from));
        if status.is_success() && error.is_none() { Ok(()) } else { Err(format!("The image {image} could not be downloaded: {}", error.unwrap_or("unknown error".into()))) }
    }
    async fn ensure_platform_or_pull(&self, image: &str, arch: &str) -> Result<()> {
        let has_tag = image.contains('@') || image.rsplit('/').next().is_some_and(|n| n.contains(':'));
        let full = if has_tag { image.to_string() } else { format!("{image}:latest") };
        let (status, body) = self.send(Method::POST, &format!("/images/create?fromImage={}&platform=linux/{arch}", crate::util::url_encode(&full)), None).await?;
        let error = body.split(|b| *b == b'\n').filter_map(|l| serde_json::from_slice::<Value>(l).ok()).find_map(|l| l["error"].as_str().or(l["message"].as_str()).map(String::from));
        if status.is_success() && error.is_none() { Ok(()) } else { Err(format!("The image {image} for {arch} could not be downloaded: {}", error.unwrap_or("unknown error".into()))) }
    }

    pub async fn create_named(&self, name: &str, body: Value) -> Result<String> {
        let v = self.call(Method::POST, &format!("/containers/create?name={}", crate::util::url_encode(name)), Some(body)).await?;
        v["Id"].as_str().map(String::from).ok_or("Docker did not return a container ID".into())
    }
    /// Asks a container to stop, and forces it after some seconds.
    pub async fn stop(&self, id: &str, seconds: u64) -> Result<()> {
        self.call(Method::POST, &format!("/containers/{id}/stop?t={seconds}"), None).await.map(|_| ())
    }
    pub async fn create_volume(&self, name: &str, labels: Option<Value>) -> Result<()> {
        self.call(Method::POST, "/volumes/create", Some(json!({"Name": name, "Labels": labels.unwrap_or(json!({}))}))).await.map(|_| ())
    }
    pub async fn remove_volume(&self, name: &str) -> Result<()> {
        self.call(Method::DELETE, &format!("/volumes/{name}?force=true"), None).await.map(|_| ())
    }
    pub async fn labelled_volumes(&self, label: &str) -> Result<Vec<String>> {
        let v = self.call(Method::GET, &format!("/volumes?filters={}", crate::util::url_encode(&json!({"label": [label]}).to_string())), None).await?;
        Ok(v["Volumes"].as_array().into_iter().flatten().filter_map(|c| c["Name"].as_str().map(String::from)).collect())
    }
    /// Makes a network if there is none with this name.
    pub async fn ensure_network(&self, name: &str, labels: Value) -> Result<()> {
        if self.send(Method::GET, &format!("/networks/{name}"), None).await?.0.is_success() {
            return Ok(());
        }
        self.call(Method::POST, "/networks/create", Some(json!({"Name": name, "Driver": "bridge", "Labels": labels}))).await.map(|_| ())
    }
    pub async fn remove_network(&self, name: &str) -> Result<()> {
        self.call(Method::DELETE, &format!("/networks/{name}"), None).await.map(|_| ())
    }

    pub async fn create(&self, body: Value) -> Result<String> {
        let v = self.call(Method::POST, "/containers/create", Some(body)).await?;
        v["Id"].as_str().map(String::from).ok_or("Docker did not return a container ID".into())
    }
    pub async fn start(&self, id: &str) -> Result<()> {
        self.call(Method::POST, &format!("/containers/{id}/start"), None).await.map(|_| ())
    }
    pub async fn inspect(&self, id: &str) -> Result<Value> {
        self.call(Method::GET, &format!("/containers/{id}/json"), None).await
    }
    /// Looks at a container that was just started. Docker can take a moment to choose its ports.
    pub async fn inspect_started(&self, id: &str) -> Result<Value> {
        for _ in 0..60 {
            let i = self.inspect(id).await?;
            let open = |v: &Value| v.as_array().is_some_and(|a| !a.is_empty());
            if i["State"]["Running"] != true || i["HostConfig"]["PortBindings"].as_object().into_iter().flatten().all(|(k, _)| open(&i["NetworkSettings"]["Ports"][k])) {
                return Ok(i);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        Err("Docker did not publish the container's ports".into())
    }
    pub async fn remove(&self, id: &str) -> Result<()> {
        self.call(Method::DELETE, &format!("/containers/{id}?force=true&v=true"), None).await.map(|_| ())
    }
    pub async fn labelled(&self, label: &str) -> Result<Vec<String>> {
        let filters = crate::util::url_encode(&json!({"label": [label]}).to_string());
        let v = self.call(Method::GET, &format!("/containers/json?all=true&filters={filters}"), None).await?;
        Ok(v.as_array().into_iter().flatten().filter_map(|c| c["Id"].as_str().map(String::from)).collect())
    }
    pub async fn logs(&self, id: &str, tail: u32) -> Result<String> {
        let (_, b) = self.send(Method::GET, &format!("/containers/{id}/logs?stdout=1&stderr=1&tail={tail}"), None).await?;
        Ok(unframe(&b))
    }
    /// Unpacks a tar file into a container.
    pub async fn unpack(&self, id: &str, to: &str, tar: Vec<u8>) -> Result<()> {
        let Some(client) = &self.client else { return Err("Docker was not found".into()) };
        let r = client.put(format!("http://docker/containers/{id}/archive?path={}", crate::util::url_encode(to))).header("content-type", "application/x-tar").body(tar).send().await.map_err(|e| e.to_string())?;
        if r.status().is_success() { Ok(()) } else { Err(r.text().await.unwrap_or_default()) }
    }
    /// Waits for a container to stop, and returns its exit code.
    pub async fn wait(&self, id: &str) -> Result<i64> {
        Ok(self.call(Method::POST, &format!("/containers/{id}/wait"), None).await?["StatusCode"].as_i64().unwrap_or(0))
    }
    /// Passes on each line a container prints, until it stops.
    pub async fn follow(&self, id: &str, line: impl FnMut(String)) -> Result<()> {
        self.follow_from(id, "0", line).await
    }
    /// The same, for what was printed after a time in seconds.
    pub async fn follow_from(&self, id: &str, since: &str, mut line: impl FnMut(String)) -> Result<()> {
        use futures_util::StreamExt;
        let Some(client) = &self.client else { return Err("Docker was not found".into()) };
        let r = client.get(format!("http://docker/containers/{id}/logs?stdout=1&stderr=1&follow=1&since={since}")).send().await.map_err(|e| e.to_string())?;
        // With a terminal, Docker sends the text as it is. Otherwise each piece says which output it is from.
        let whole = r.headers().get("content-type").is_some_and(|t| t.as_bytes().ends_with(b"raw-stream"));
        let (mut raw, mut body) = (vec![], r.bytes_stream());
        // One unfinished line for each of standard output and error.
        let mut parts: [Vec<u8>; 3] = Default::default();
        while let Some(Ok(b)) = body.next().await {
            if whole {
                raw.extend_from_slice(&[1, 0, 0, 0]);
                raw.extend_from_slice(&(b.len() as u32).to_be_bytes());
            }
            raw.extend_from_slice(&b);
            while raw.len() >= 8 {
                let n = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]) as usize;
                if raw.len() < 8 + n {
                    break;
                }
                let part = &mut parts[(raw[0] as usize).min(2)];
                part.extend_from_slice(&raw[8..8 + n]);
                raw.drain(..8 + n);
                while let Some(end) = part.iter().position(|b| *b == b'\n') {
                    let text: Vec<u8> = part.drain(..=end).collect();
                    line(String::from_utf8_lossy(&text[..end]).trim_end_matches('\r').to_string());
                }
            }
        }
        for p in parts.iter().filter(|p| !p.is_empty()) {
            line(String::from_utf8_lossy(p).into_owned());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn log_frames() {
        let b = b"\x01\0\0\0\0\0\0\x03hi\n\x02\0\0\0\0\0\0\x04err\n";
        assert_eq!(super::unframe(b), "hi\nerr\n");
        assert_eq!(super::unframe(&b[..10]), "hi");
    }
}
