//! What agents, functions and tasks share: the containers this emulator starts.
use crate::{docker::Docker, error::Result, kv::Kv};
use serde_json::{Value, json};
use std::sync::Arc;

pub struct Containers {
    pub docker: Docker,
    /// Marks the containers that belong to this data folder.
    label: String,
    pub in_container: bool,
    pub port: u16,
    /// Where SDKs send X-Ray segments.
    pub xray_port: u16,
    making: tokio::sync::Mutex<()>,
    /// Set when the emulator stops, so nothing new starts and vanished containers are no surprise.
    pub closing: std::sync::atomic::AtomicBool,
    creating: Arc<tokio::sync::RwLock<()>>,
    pub ecr: std::sync::OnceLock<Arc<crate::ecr::Ecr>>,
}

/// The image's name without the address of a private registry on AWS.
fn in_ecr(image: &str) -> Option<&str> {
    let (host, name) = image.split_once('/')?;
    (host.contains(".dkr.ecr.") && host.ends_with(".amazonaws.com")).then_some(name)
}

/// How a new container is connected, and where it finds this emulator.
pub struct Link {
    /// The network to join, when the emulator runs in Docker itself.
    pub network: Option<String>,
    pub host: String,
    pub settings: Value,
    ports: [String; 2],
}

impl Link {
    /// Inside a container, 127.0.0.1 is the container itself. Settings such as queue URLs that
    /// point at this emulator are changed to an address that works there.
    pub fn local(&self, value: &str) -> String {
        // Load balancers, APIs and function URLs have names that only this computer can look up.
        let named = regex_lite::Regex::new(r"//([a-z0-9-]+)\.(elb|execute-api|lambda-url)\.[a-z0-9-]+\.localhost:(\d+)").unwrap();
        let mut out = named.replace_all(value, |c: &regex_lite::Captures| {
            if !self.ports.iter().any(|p| *p == c[3]) {
                return c[0].to_string();
            }
            format!("//{}:{}/_{}/{}", self.host, self.ports[0], match &c[2] { "elb" => "elb", "execute-api" => "api", _ => "url" }, &c[1])
        }).into_owned();
        for (name, port) in ["127.0.0.1", "localhost"].iter().flat_map(|n| self.ports.iter().map(move |p| (n, p))) {
            let from = format!("//{name}:{port}");
            let to = format!("//{}:{}", self.host, self.ports[0]);
            let mut at = 0;
            while let Some(i) = out[at..].find(&from).map(|i| i + at) {
                // Port 4566 must not match 45660.
                if out[i + from.len()..].starts_with(|c: char| c.is_ascii_digit()) {
                    at = i + from.len();
                } else {
                    out.replace_range(i..i + from.len(), &to);
                    at = i + to.len();
                }
            }
        }
        out
    }
}

impl Containers {
    pub fn new(kv: &Kv, in_container: bool, port: u16, xray_port: u16) -> Result<Arc<Containers>> {
        let instance = match kv.get("instance", "id")? {
            Some(v) => v.as_str().unwrap_or("").to_string(),
            None => {
                let id = uuid::Uuid::new_v4().simple().to_string();
                kv.put("instance", "id", &json!(id))?;
                id
            }
        };
        Ok(Arc::new(Containers { docker: Docker::new(), label: format!("stuntstack.instance={instance}"), in_container, port, xray_port, making: Default::default(), closing: Default::default(), creating: Default::default(), ecr: Default::default() }))
    }

    /// The image that a name in a private registry on AWS stands for: one that was built here, or one
    /// that was pushed to this emulator's registry. AWS is never contacted. Other names stay as they are.
    pub async fn private_image(&self, image: &str, arch: Option<&str>) -> std::result::Result<Option<String>, String> {
        let Some(ecr) = self.ecr.get() else { return Ok(None) };
        let Some(name) = in_ecr(image).or(image.strip_prefix(&format!("{}/", ecr.host))).or(image.strip_prefix(&format!("localhost:{}/", self.public_port()))) else { return Ok(None) };
        if let Some(pushed) = ecr.held(name) {
            // A tag may have been pushed again since. What is here already is not downloaded twice.
            match self.docker.refresh(&pushed, arch).await {
                Err(e) if !self.docker.has_image(&pushed).await? => return Err(e),
                _ => return Ok(Some(pushed)),
            }
        }
        for local in [image, name] {
            if self.docker.has_image(local).await? { return Ok(Some(local.into())) }
        }
        Err(format!("{image} is a private registry on AWS, which this emulator does not contact. Build the image here first: docker build -t {name} . or push it to {}/{name}", ecr.host))
    }

    /// Removes every container this emulator started, including any left by a crash.
    pub async fn remove_all(&self) {
        let ids = self.docker.labelled(&self.label).await.unwrap_or_default();
        futures_util::future::join_all(ids.iter().map(|id| self.docker.remove(id))).await;
        for v in self.docker.labelled_volumes(&self.label).await.unwrap_or_default() {
            let _ = self.docker.remove_volume(&v).await;
        }
        let _ = self.docker.remove_network(&self.network_name()).await;
    }

    /// Creates a named container. If the caller gives up halfway, the work still finishes, and
    /// `settled` waits for it, so that a cleanup never misses a container.
    pub async fn create(self: &Arc<Self>, name: String, spec: Value) -> std::result::Result<String, String> {
        let hold = self.creating.clone().read_owned().await;
        if self.closing.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("The emulator is stopping".into());
        }
        let me = self.clone();
        tokio::spawn(async move {
            let _hold = hold;
            me.docker.create_named(&name, spec).await
        }).await.map_err(|e| e.to_string())?
    }
    pub async fn settled(&self) {
        drop(self.creating.write().await);
    }

    fn network_name(&self) -> String {
        format!("stuntstack-{}", &self.label[self.label.len() - 12..])
    }

    /// A network where tasks can find each other by name.
    pub async fn network(&self) -> std::result::Result<String, String> {
        let name = self.network_name();
        let _one = self.making.lock().await;
        self.docker.ensure_network(&name, self.labels("network", "tasks")).await?;
        Ok(name)
    }

    pub fn labels(&self, kind: &str, name: &str) -> Value {
        let (label, value) = self.label.split_once('=').unwrap();
        let kind = format!("stuntstack.{kind}");
        json!({label: value, kind: name})
    }

    /// This emulator's network and address, when it runs in Docker itself.
    async fn own_network(&self) -> std::result::Result<(String, String), String> {
        let host = std::fs::read_to_string("/etc/hostname").map_err(|e| e.to_string())?;
        let me = self.docker.inspect(host.trim()).await?;
        me["NetworkSettings"]["Networks"].as_object().and_then(|n| n.iter().next())
            .and_then(|(name, v)| Some((name.clone(), v["IPAddress"].as_str().filter(|ip| !ip.is_empty())?.to_string())))
            .ok_or("The emulator's own container has no network".into())
    }

    /// The port on this computer, which compose.yaml may map to another one in the container.
    pub fn public_port(&self) -> String {
        std::env::var("STUNTSTACK_PUBLIC_PORT").ok().filter(|p| !p.is_empty()).unwrap_or(self.port.to_string())
    }

    pub async fn link(&self) -> std::result::Result<Link, String> {
        let mut settings = json!({"NanoCpus": 2_000_000_000u64, "Init": true});
        let ports = [self.port.to_string(), self.public_port()];
        if self.in_container {
            // An IP address, because SDKs put bucket names in front of host names.
            let (network, host) = self.own_network().await?;
            settings["NetworkMode"] = json!(network);
            // SDKs put "sync-" in front of the host name to run a workflow and wait for it.
            settings["ExtraHosts"] = json!([format!("sync-{host}:{host}")]);
            return Ok(Link { network: Some(network), host, settings, ports });
        }
        settings["ExtraHosts"] = json!(["sync-host.docker.internal:host-gateway"]);
        if cfg!(target_os = "linux") {
            settings["ExtraHosts"] = json!(["host.docker.internal:host-gateway", "sync-host.docker.internal:host-gateway"]);
        }
        Ok(Link { network: None, host: "host.docker.internal".into(), settings, ports })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_images() {
        assert_eq!(in_ecr("123456789012.dkr.ecr.us-east-1.amazonaws.com/team/app:1"), Some("team/app:1"));
        assert_eq!(in_ecr("public.ecr.aws/x/y"), None);
        assert_eq!(in_ecr("nginx"), None);
    }
    #[test]
    fn local_addresses() {
        let l = Link { network: None, host: "h".into(), settings: json!({}), ports: ["4566".into(), "5000".into()] };
        assert_eq!(l.local("http://127.0.0.1:4566/0/q,http://localhost:5000/x"), "http://h:4566/0/q,http://h:4566/x");
        assert_eq!(l.local("http://web-1a.elb.us-east-1.localhost:5000/x ws://ab.execute-api.us-east-1.localhost:4566/dev"), "http://h:4566/_elb/web-1a/x ws://h:4566/_api/ab/dev");
        assert_eq!(l.local("http://localhost:45660 http://localhost:3000"), "http://localhost:45660 http://localhost:3000");
    }
}
