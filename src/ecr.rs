//! ECR: a small image registry that Docker can push to and pull from, and the API that manages it.
use crate::{Scope, awsjson, error::{AwsError, Result, err}, kv::Kv, util::now_ms};
use axum::{body::Body, http::{Method, Request, Response}};
use base64::{Engine, prelude::BASE64_STANDARD as B64};
use futures_util::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, path::{Path, PathBuf}, sync::{Arc, Mutex}};
use tokio::io::AsyncWriteExt;

const REPO: &str = "ecr-repository";
const IMAGE: &str = "ecr-image";

pub struct Ecr {
    kv: Arc<Kv>,
    folder: PathBuf,
    /// How Docker reaches the registry, such as `localhost:4566`. Docker allows names that end in "localhost" without HTTPS.
    pub host: String,
    lock: Mutex<()>,
}

fn invalid(m: impl Into<String>) -> AwsError {
    AwsError::new(400, "InvalidParameterException", m)
}
fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}
/// The hash in `sha256:...`, if it is one.
fn hash(digest: &str) -> Option<&str> {
    digest.strip_prefix("sha256:").filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}
/// Everything a manifest points to.
fn parts(manifest: &Value) -> Vec<&str> {
    [&manifest["config"]].into_iter().chain(list(&manifest["layers"])).chain(list(&manifest["manifests"])).filter_map(|p| p["digest"].as_str()).collect()
}
fn oops(status: u16, code: &str, m: impl Into<String>) -> Response<Body> {
    let m: String = m.into();
    Response::builder().status(status).header("content-type", "application/json").body(Body::from(json!({"errors": [{"code": code, "message": m}]}).to_string())).unwrap()
}

impl Ecr {
    pub fn open(data_dir: &Path, kv: Arc<Kv>, host: String) -> Result<Arc<Ecr>> {
        let folder = data_dir.join("ecr");
        let _ = std::fs::remove_dir_all(folder.join("uploads"));
        std::fs::create_dir_all(folder.join("uploads"))?;
        std::fs::create_dir_all(folder.join("blobs"))?;
        let e = Arc::new(Ecr { kv, folder, host, lock: Mutex::default() });
        e.sweep()?;
        Ok(e)
    }

    /// Removes layers that no image uses any more.
    fn sweep(&self) -> Result<()> {
        let images = self.kv.list(IMAGE)?;
        let manifests: Vec<Value> = images.iter().filter_map(|i| serde_json::from_str(i["manifest"].as_str()?).ok()).collect();
        let used: HashSet<&str> = manifests.iter().flat_map(parts).filter_map(hash).collect();
        for f in std::fs::read_dir(self.folder.join("blobs"))?.flatten() {
            if !f.file_name().to_str().is_some_and(|n| used.contains(n)) {
                let _ = std::fs::remove_file(f.path());
            }
        }
        Ok(())
    }

    fn blob(&self, digest: &str) -> Option<PathBuf> {
        hash(digest).map(|h| self.folder.join("blobs").join(h))
    }
    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The name Docker knows an image by, if it was pushed here.
    pub fn held(&self, name: &str) -> Option<String> {
        let (repo, tag) = match name.split_once('@') { Some(x) => x, None => name.rsplit_once(':').unwrap_or((name, "latest")) };
        let found = self.kv.list(IMAGE).ok()?.iter().any(|i| i["repo"] == repo && (i["digest"] == tag || list(&i["tags"]).any(|t| t == tag)));
        found.then(|| format!("{}/{name}", self.host))
    }

    // ---- the API ----

    pub async fn handle(&self, req: Request<Body>, scope: &Scope) -> Response<Body> {
        let go = async {
            let (op, input) = awsjson::read(req, 8 << 20).await?;
            let _guard = self.guard();
            self.call(&op, &input, scope)
        };
        go.await.map_or_else(|e: AwsError| e.json_response(), |v| awsjson::reply(&v))
    }

    fn repo(&self, input: &Value, scope: &Scope) -> Result<Value> {
        let name = input["repositoryName"].as_str().unwrap_or("");
        self.kv.get(REPO, &Self::arn(scope, name))?.ok_or_else(|| AwsError::new(400, "RepositoryNotFoundException", format!("The repository with name '{name}' does not exist in the registry with id '{}'", scope.account())))
    }
    fn arn(scope: &Scope, name: &str) -> String {
        format!("arn:aws:ecr:{}:{}:repository/{name}", scope.region, scope.account())
    }
    fn images(&self, repo: &Value) -> Result<Vec<Value>> {
        self.kv.under(IMAGE, &format!("{}|", repo["repositoryArn"].as_str().unwrap_or("")))
    }
    fn save(&self, i: &Value) -> Result<()> {
        self.kv.put(IMAGE, &format!("{}|{}", i["arn"].as_str().unwrap_or(""), i["digest"].as_str().unwrap_or("")), i)
    }

    fn call(&self, op: &str, input: &Value, scope: &Scope) -> Result<Value> {
        let show = |r: &Value| { let mut r = r.clone(); r.as_object_mut().unwrap().retain(|k, _| !k.starts_with('_')); r["repositoryUri"] = json!(format!("{}/{}", self.host, r["repositoryName"].as_str().unwrap_or(""))); r };
        let same = |id: &Value, i: &Value| (id["imageDigest"].is_null() || id["imageDigest"] == i["digest"]) && (id["imageTag"].is_null() || list(&i["tags"]).any(|t| *t == id["imageTag"]));
        match op {
            "CreateRepository" => {
                let name = input["repositoryName"].as_str().unwrap_or("");
                let fine = name.split('/').all(|p| p.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit()) && p.ends_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit()) && p.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b)));
                if !(2..=256).contains(&name.len()) || !fine {
                    return Err(invalid(format!("Invalid parameter at 'repositoryName' failed to satisfy constraint: 'must satisfy regular expression '(?:[a-z0-9]+(?:[._-][a-z0-9]+)*/)*[a-z0-9]+(?:[._-][a-z0-9]+)*'' ({name})")));
                }
                let arn = Self::arn(scope, name);
                if self.kv.get(REPO, &arn)?.is_some() {
                    return err(400, "RepositoryAlreadyExistsException", format!("The repository with name '{name}' already exists in the registry with id '{}'", scope.account()));
                }
                let r = json!({"repositoryArn": arn, "registryId": scope.account(), "repositoryName": name, "repositoryUri": "", "createdAt": now_ms() as f64 / 1000.0,
                    "imageTagMutability": input["imageTagMutability"].as_str().unwrap_or("MUTABLE"), "imageScanningConfiguration": if input["imageScanningConfiguration"].is_null() { json!({"scanOnPush": false}) } else { input["imageScanningConfiguration"].clone() },
                    "encryptionConfiguration": if input["encryptionConfiguration"].is_null() { json!({"encryptionType": "AES256"}) } else { input["encryptionConfiguration"].clone() }, "_tags": input["tags"].as_array().cloned().unwrap_or_default()});
                self.kv.put(REPO, &arn, &r)?;
                Ok(json!({"repository": show(&r)}))
            }
            "DescribeRepositories" => {
                let mut all = vec![];
                match input["repositoryNames"].as_array().filter(|n| !n.is_empty()) {
                    Some(names) => for n in names { all.push(show(&self.repo(&json!({"repositoryName": n}), scope)?)) },
                    None => all.extend(self.kv.under(REPO, &Self::arn(scope, ""))?.iter().map(show)),
                }
                Ok(json!({"repositories": all}))
            }
            "DeleteRepository" => {
                let r = self.repo(input, scope)?;
                let images = self.images(&r)?;
                if !images.is_empty() && input["force"] != true {
                    return err(400, "RepositoryNotEmptyException", format!("The repository with name '{}' in registry with id '{}' cannot be deleted because it still contains images", r["repositoryName"].as_str().unwrap_or(""), scope.account()));
                }
                for i in images {
                    self.kv.delete(IMAGE, &format!("{}|{}", i["arn"].as_str().unwrap_or(""), i["digest"].as_str().unwrap_or("")))?;
                }
                self.kv.delete(REPO, r["repositoryArn"].as_str().unwrap_or(""))?;
                self.sweep()?;
                Ok(json!({"repository": show(&r)}))
            }
            // Any name and password will do: requests are not checked here.
            "GetAuthorizationToken" => Ok(json!({"authorizationData": [{"authorizationToken": B64.encode("AWS:local"), "expiresAt": (now_ms() / 1000 + 43200) as f64, "proxyEndpoint": format!("http://{}", self.host)}]})),
            "ListImages" => {
                let status = input["filter"]["tagStatus"].as_str().unwrap_or("ANY");
                let all: Vec<Value> = self.images(&self.repo(input, scope)?)?.iter().flat_map(|i| {
                    let tags: Vec<Value> = list(&i["tags"]).map(|t| json!({"imageDigest": i["digest"], "imageTag": t})).collect();
                    if tags.is_empty() { if status == "TAGGED" { vec![] } else { vec![json!({"imageDigest": i["digest"]})] } } else if status == "UNTAGGED" { vec![] } else { tags }
                }).collect();
                Ok(json!({"imageIds": all}))
            }
            "DescribeImages" => {
                let r = self.repo(input, scope)?;
                let images = self.images(&r)?;
                let ids = input["imageIds"].as_array().cloned().unwrap_or_default();
                if let Some(id) = ids.iter().find(|id| !images.iter().any(|i| same(id, i))) {
                    return err(400, "ImageNotFoundException", format!("The image with imageId {{imageDigest:'{}', imageTag:'{}'}} does not exist within the repository with name '{}' in the registry with id '{}'", id["imageDigest"].as_str().unwrap_or("null"), id["imageTag"].as_str().unwrap_or("null"), r["repositoryName"].as_str().unwrap_or(""), scope.account()));
                }
                let all: Vec<Value> = images.iter().filter(|i| ids.is_empty() || ids.iter().any(|id| same(id, i))).map(|i| {
                    let mut d = json!({"registryId": scope.account(), "repositoryName": i["repo"], "imageDigest": i["digest"], "imageSizeInBytes": i["size"], "imagePushedAt": i["at"], "imageManifestMediaType": i["kind"]});
                    if list(&i["tags"]).next().is_some() { d["imageTags"] = i["tags"].clone(); }
                    d
                }).collect();
                Ok(json!({"imageDetails": all}))
            }
            "BatchGetImage" | "BatchDeleteImage" => {
                let r = self.repo(input, scope)?;
                let (mut good, mut bad) = (vec![], vec![]);
                for id in list(&input["imageIds"]) {
                    let Some(mut i) = self.images(&r)?.into_iter().find(|i| same(id, i)) else {
                        bad.push(json!({"imageId": id, "failureCode": "ImageNotFound", "failureReason": "Requested image not found"}));
                        continue;
                    };
                    let mut full = id.clone();
                    full["imageDigest"] = i["digest"].clone();
                    if op == "BatchGetImage" {
                        good.push(json!({"registryId": scope.account(), "repositoryName": i["repo"], "imageId": full, "imageManifest": i["manifest"], "imageManifestMediaType": i["kind"]}));
                        continue;
                    }
                    // By tag, only the tag goes, unless it was the last one.
                    let tags = i["tags"].as_array_mut().unwrap();
                    tags.retain(|t| !id["imageTag"].is_null() && *t != id["imageTag"]);
                    if tags.is_empty() { self.kv.delete(IMAGE, &format!("{}|{}", i["arn"].as_str().unwrap_or(""), i["digest"].as_str().unwrap_or("")))?; } else { self.save(&i)?; }
                    good.push(full);
                }
                Ok(if op == "BatchGetImage" { json!({"images": good, "failures": bad}) } else { json!({"imageIds": good, "failures": bad}) })
            }
            "PutImageTagMutability" | "PutImageScanningConfiguration" => {
                let mut r = self.repo(input, scope)?;
                let k = if op == "PutImageTagMutability" { "imageTagMutability" } else { "imageScanningConfiguration" };
                r[k] = input[k].clone();
                self.kv.put(REPO, r["repositoryArn"].as_str().unwrap_or(""), &r)?;
                Ok(json!({"registryId": scope.account(), "repositoryName": r["repositoryName"], k: r[k]}))
            }
            "SetRepositoryPolicy" | "GetRepositoryPolicy" | "DeleteRepositoryPolicy" | "PutLifecyclePolicy" | "GetLifecyclePolicy" | "DeleteLifecyclePolicy" => {
                let mut r = self.repo(input, scope)?;
                let (held, field, missing) = if op.ends_with("RepositoryPolicy") { ("_policy", "policyText", "RepositoryPolicyNotFoundException") } else { ("_lifecycle", "lifecyclePolicyText", "LifecyclePolicyNotFoundException") };
                if op.starts_with("Set") || op.starts_with("Put") {
                    let text = input[field].as_str().unwrap_or("");
                    serde_json::from_str::<Value>(text).map_err(|_| invalid(format!("Invalid parameter at '{field}': it is not valid JSON")))?;
                    r[held] = json!(text);
                } else if r[held].is_null() {
                    return err(400, missing, format!("No policy was found for the repository '{}'", r["repositoryName"].as_str().unwrap_or("")));
                }
                let out = json!({"registryId": scope.account(), "repositoryName": r["repositoryName"], field: r[held]});
                if op.starts_with("Delete") { r[held] = Value::Null; }
                self.kv.put(REPO, r["repositoryArn"].as_str().unwrap_or(""), &r)?;
                Ok(out)
            }
            "TagResource" | "UntagResource" | "ListTagsForResource" => {
                let arn = input["resourceArn"].as_str().unwrap_or("");
                let mut r = self.kv.get(REPO, arn)?.ok_or_else(|| AwsError::new(400, "RepositoryNotFoundException", format!("The repository {arn} does not exist")))?;
                if op == "ListTagsForResource" { return Ok(json!({"tags": r["_tags"]})); }
                let tags = r["_tags"].as_array_mut().unwrap();
                tags.retain(|t| !list(&input["tags"]).any(|n| n["Key"] == t["Key"]) && !list(&input["tagKeys"]).any(|k| *k == t["Key"]));
                tags.extend(list(&input["tags"]).cloned());
                self.kv.put(REPO, arn, &r)?;
                Ok(json!({}))
            }
            _ => Err(AwsError::not_implemented(format!("ecr:{op}"))),
        }
    }

    // ---- the registry that Docker talks to ----

    pub async fn registry(&self, req: Request<Body>) -> Response<Body> {
        self.serve(req).await.unwrap_or_else(|e| oops(500, "UNKNOWN", e.message))
    }

    async fn serve(&self, req: Request<Body>) -> Result<Response<Body>> {
        let (head, body) = req.into_parts();
        let path = head.uri.path().trim_start_matches("/v2").trim_matches('/').to_string();
        let reply = |status: u16| Response::builder().status(status).header("docker-distribution-api-version", "registry/2.0");
        if path.is_empty() {
            return Ok(reply(200).header("content-type", "application/json").body(Body::from("{}")).unwrap());
        }
        let place = ["/blobs/uploads", "/blobs/", "/manifests/", "/tags/list"].into_iter().find_map(|k| path.rfind(k).map(|i| (path[..i].to_string(), k, path[i + k.len()..].trim_matches('/').to_string())));
        let Some((name, kind, id)) = place else { return Ok(oops(404, "UNSUPPORTED", "This registry address is not known")) };
        // The registry's address has no region, so the name alone finds the repository.
        let Some(repo) = self.kv.list(REPO)?.into_iter().find(|r| r["repositoryName"] == name.as_str()) else {
            return Ok(oops(404, "NAME_UNKNOWN", format!("The repository with name '{name}' does not exist. Create it first with CreateRepository")));
        };
        let query = crate::util::parse_form(head.uri.query().unwrap_or("")).unwrap_or_default();
        let q = |k: &str| query.iter().find(|x| x.0 == k).map(|x| x.1.as_str());
        let get = head.method == Method::GET;
        match (&head.method, kind) {
            (&Method::GET | &Method::HEAD, "/blobs/") => {
                let Some(size) = self.blob(&id).and_then(|p| p.metadata().ok()).map(|m| m.len()) else { return Ok(oops(404, "BLOB_UNKNOWN", "This layer is not here")) };
                let r = reply(200).header("content-length", size).header("content-type", "application/octet-stream").header("docker-content-digest", &id);
                Ok(r.body(if get { Body::from_stream(tokio_util::io::ReaderStream::new(tokio::fs::File::open(self.blob(&id).unwrap()).await?)) } else { Body::empty() }).unwrap())
            }
            (&Method::POST, "/blobs/uploads") => {
                if let Some(d) = q("mount") && self.blob(d).is_some_and(|p| p.exists()) {
                    return Ok(reply(201).header("location", format!("/v2/{name}/blobs/{d}")).header("docker-content-digest", d).body(Body::empty()).unwrap());
                }
                let up = uuid::Uuid::new_v4().to_string();
                let to = self.folder.join("uploads").join(&up);
                write(&to, body).await?;
                if let Some(d) = q("digest") {
                    return self.finish(&to, d, &name).await;
                }
                Ok(reply(202).header("location", format!("/v2/{name}/blobs/uploads/{up}")).header("range", "0-0").header("docker-upload-uuid", up).body(Body::empty()).unwrap())
            }
            (m, "/blobs/uploads") => {
                let to = self.folder.join("uploads").join(uuid::Uuid::parse_str(&id).map(|u| u.to_string()).unwrap_or("none".into()));
                let Ok(size) = to.metadata().map(|m| m.len()) else { return Ok(oops(404, "BLOB_UPLOAD_UNKNOWN", "This upload is not known")) };
                let progress = |status: u16, size: u64| reply(status).header("location", format!("/v2/{name}/blobs/uploads/{id}")).header("range", format!("0-{}", size.saturating_sub(1))).header("docker-upload-uuid", &id).body(Body::empty()).unwrap();
                match *m {
                    Method::GET => Ok(progress(204, size)),
                    Method::DELETE => { tokio::fs::remove_file(to).await?; Ok(reply(204).body(Body::empty()).unwrap()) }
                    Method::PATCH => { write(&to, body).await?; Ok(progress(202, to.metadata()?.len())) }
                    Method::PUT => { write(&to, body).await?; self.finish(&to, q("digest").unwrap_or(""), &name).await }
                    _ => Ok(oops(405, "UNSUPPORTED", "Not supported")),
                }
            }
            (&Method::GET | &Method::HEAD, "/manifests/") => {
                let Some(i) = self.images(&repo)?.into_iter().find(|i| i["digest"] == id.as_str() || list(&i["tags"]).any(|t| t == id.as_str())) else { return Ok(oops(404, "MANIFEST_UNKNOWN", "Requested image not found")) };
                let text = i["manifest"].as_str().unwrap_or("").to_string();
                let r = reply(200).header("content-type", i["kind"].as_str().unwrap_or("")).header("docker-content-digest", i["digest"].as_str().unwrap_or("")).header("content-length", text.len());
                Ok(r.body(if get { Body::from(text) } else { Body::empty() }).unwrap())
            }
            (&Method::PUT, "/manifests/") => {
                let bytes = axum::body::to_bytes(body, 4 << 20).await.map_err(|_| invalid("The manifest is too large"))?;
                let Ok(m) = serde_json::from_slice::<Value>(&bytes) else { return Ok(oops(400, "MANIFEST_INVALID", "The manifest is not JSON")) };
                let digest = format!("sha256:{}", hex::encode(Sha256::digest(&bytes)));
                if id.starts_with("sha256:") && id != digest { return Ok(oops(400, "DIGEST_INVALID", "The manifest does not match its digest")) }
                let _guard = self.guard();
                let images = self.images(&repo)?;
                if let Some(lost) = parts(&m).into_iter().find(|d| !self.blob(d).is_some_and(|p| p.exists()) && !images.iter().any(|i| i["digest"] == *d)) {
                    return Ok(oops(400, "MANIFEST_BLOB_UNKNOWN", format!("The layer {lost} was not pushed")));
                }
                let kind = head.headers.get("content-type").and_then(|v| v.to_str().ok()).or(m["mediaType"].as_str()).unwrap_or("application/vnd.docker.distribution.manifest.v2+json");
                let size: u64 = [&m["config"]].into_iter().chain(list(&m["layers"])).filter_map(|p| p["size"].as_u64()).sum();
                let mut mine = images.iter().find(|i| i["digest"] == digest.as_str()).cloned().unwrap_or(json!({"arn": repo["repositoryArn"], "repo": name, "digest": digest, "tags": [], "kind": kind, "manifest": String::from_utf8_lossy(&bytes), "at": now_ms() as f64 / 1000.0,
                    "size": size}));
                if !id.starts_with("sha256:") {
                    for mut other in images.into_iter().filter(|i| i["digest"] != digest.as_str() && list(&i["tags"]).any(|t| t == id.as_str())) {
                        if repo["imageTagMutability"] == "IMMUTABLE" { return Ok(oops(400, "TAG_INVALID", format!("The image tag '{id}' already exists in the '{name}' repository and cannot be overwritten because the repository is immutable."))) }
                        other["tags"].as_array_mut().unwrap().retain(|t| t != id.as_str());
                        self.save(&other)?;
                    }
                    let tags = mine["tags"].as_array_mut().unwrap();
                    if !tags.iter().any(|t| t == id.as_str()) { tags.push(json!(id)); }
                }
                self.save(&mine)?;
                Ok(reply(201).header("location", format!("/v2/{name}/manifests/{digest}")).header("docker-content-digest", digest).body(Body::empty()).unwrap())
            }
            (&Method::GET, "/tags/list") => {
                let tags: Vec<Value> = self.images(&repo)?.iter().flat_map(|i| list(&i["tags"]).cloned().collect::<Vec<_>>()).collect();
                Ok(reply(200).header("content-type", "application/json").body(Body::from(json!({"name": name, "tags": tags}).to_string())).unwrap())
            }
            _ => Ok(oops(405, "UNSUPPORTED", "Not supported")),
        }
    }

    /// Checks a finished upload against its hash and keeps it.
    async fn finish(&self, from: &Path, digest: &str, name: &str) -> Result<Response<Body>> {
        let path = from.to_path_buf();
        let real = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
            let mut h = Sha256::new();
            let mut f = std::fs::File::open(path)?;
            let mut buffer = vec![0; 1 << 20];
            loop {
                let n = std::io::Read::read(&mut f, &mut buffer)?;
                if n == 0 { return Ok(format!("sha256:{}", hex::encode(h.finalize()))) }
                h.update(&buffer[..n]);
            }
        }).await??;
        if real != digest {
            let _ = tokio::fs::remove_file(from).await;
            return Ok(oops(400, "DIGEST_INVALID", "The layer does not match its digest"));
        }
        tokio::fs::rename(from, self.blob(digest).unwrap()).await?;
        Ok(Response::builder().status(201).header("location", format!("/v2/{name}/blobs/{digest}")).header("docker-content-digest", digest).body(Body::empty()).unwrap())
    }
}

/// Adds a request's body to the end of a file.
async fn write(to: &Path, body: Body) -> Result<()> {
    let mut f = tokio::fs::OpenOptions::new().create(true).append(true).open(to).await?;
    let mut s = body.into_data_stream();
    while let Some(b) = s.next().await {
        f.write_all(&b.map_err(|e| invalid(e.to_string()))?).await?;
    }
    f.flush().await?;
    Ok(())
}
