//! Amazon S3's REST API.
mod ingest;
mod list;
mod notify;
pub mod store;

use crate::{
    Scope,
    checksum::{ALL, Alg, Hasher},
    error::{AwsError, Result, err},
    util::{http_date, iso, now_ms, parse_amz_date, parse_form, parse_http_date, url_decode},
    xml::{self, child, elements, tag},
};
use axum::{
    body::Body,
    http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, response::Builder},
};
use ingest::{Ingested, header};
use md5::{Digest, Md5};
use std::{collections::BTreeMap, sync::Arc};
use store::{Attrs, Checksum, Object, Part, Store, WriteCond};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

const OWNER_ID: &str = "<ID>75aa57f09aa0c8caeab4f8c24e99d10f8e7faeebf76c078efc7c6caea54ba06a</ID><DisplayName>local</DisplayName>";
const OWNER: &str = "<Owner><ID>75aa57f09aa0c8caeab4f8c24e99d10f8e7faeebf76c078efc7c6caea54ba06a</ID><DisplayName>local</DisplayName></Owner>";
const MIN_PART: u64 = 5 << 20;

/// Bucket settings that are saved and returned, but do not change behaviour yet.
/// Each has the error AWS gives when the setting is missing.
const STORED: &[(&str, &str)] = &[
    ("cors", "NoSuchCORSConfiguration"),
    ("encryption", "ServerSideEncryptionConfigurationNotFoundError"),
    ("lifecycle", "NoSuchLifecycleConfiguration"),
    ("ownershipControls", "OwnershipControlsNotFoundError"),
    ("policy", "NoSuchBucketPolicy"),
    ("publicAccessBlock", "NoSuchPublicAccessBlockConfiguration"),
    ("tagging", "NoSuchTagSet"),
];

/// Sub-resources that select a different operation. Any that reach the end of
/// routing are refused, so they are never mistaken for a plain read or write.
const SUBRESOURCES: &[&str] = &[
    "accelerate", "acl", "analytics", "annotation", "attributes", "cors", "encryption", "intelligent-tiering", "inventory",
    "legal-hold", "lifecycle", "location", "logging", "metadataConfiguration", "metadataTable", "metrics", "notification",
    "object-lock", "ownershipControls", "partNumber", "policy", "policyStatus", "publicAccessBlock", "renameObject",
    "replication", "requestPayment", "restore", "retention", "select", "session", "tagging", "torrent", "uploadId",
    "uploads", "versioning", "versions", "website",
];

const KEPT_HEADERS: &[&str] = &[
    "cache-control", "content-disposition", "content-encoding", "content-language", "content-type", "expires",
    "x-amz-server-side-encryption", "x-amz-server-side-encryption-aws-kms-key-id", "x-amz-website-redirect-location",
];

const STORAGE_CLASSES: &[&str] = &[
    "STANDARD", "REDUCED_REDUNDANCY", "STANDARD_IA", "ONEZONE_IA", "INTELLIGENT_TIERING", "GLACIER", "DEEP_ARCHIVE", "GLACIER_IR",
];

pub struct Ctx {
    store: Arc<Store>,
    method: Method,
    bucket: String,
    key: String,
    query: Vec<(String, String)>,
    headers: HeaderMap,
    region: String,
    account: String,
}

impl Ctx {
    fn notify(&self, event: &str, key: &str, o: Option<&Object>, version: Option<&str>) {
        notify::send(&self.store, (&self.bucket, &self.account), event, key, o, version);
    }

    /// Deletes an object and tells whoever wants to know.
    fn delete(&self, key: &str, version: Option<&str>) -> Result<store::Deleted> {
        let d = self.store.delete(&self.bucket, key, version)?;
        let marked = d.delete_marker && version.is_none();
        self.notify(if marked { "ObjectRemoved:DeleteMarkerCreated" } else { "ObjectRemoved:Delete" }, key, None, d.version_id.as_deref());
        Ok(d)
    }

    fn q(&self, name: &str) -> Option<&str> {
        self.query.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
    fn h(&self, name: &str) -> Option<&str> {
        header(&self.headers, name)
    }
    fn version(&self) -> Option<&str> {
        self.q("versionId").filter(|v| !v.is_empty())
    }
}

pub(crate) fn xml_ok(root: &str, inner: String) -> Response<Body> {
    Response::builder()
        .header("content-type", "application/xml")
        .body(Body::from(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<{root} xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">{inner}</{root}>"
        )))
        .unwrap()
}

fn empty(status: u16) -> Response<Body> {
    Response::builder().status(status).body(Body::empty()).unwrap()
}

/// Finds a bucket named in the host, as in `my-bucket.s3.localhost:4566`.
fn host_bucket(host: &str) -> Option<&str> {
    let host = host.split(':').next()?;
    // From a container, this computer has another name.
    let name = host.strip_suffix(".localhost").or(host.strip_suffix(".host.docker.internal"))?;
    if name == "s3" || (name.starts_with("s3.") && !name[3..].contains('.')) {
        return None;
    }
    if let Some(b) = name.strip_suffix(".s3") {
        return Some(b);
    }
    Some(name.rsplit_once(".s3.").filter(|(_, region)| !region.contains('.')).map_or(name, |(b, _)| b))
}

fn check_presigned(query: &[(String, String)]) -> Result<()> {
    let get = |n: &str| query.iter().find(|(k, _)| k == n).map(|(_, v)| v.as_str());
    if get("X-Amz-Signature").is_none() {
        return Ok(());
    }
    let start = get("X-Amz-Date").and_then(parse_amz_date);
    let ttl = get("X-Amz-Expires").and_then(|e| e.parse::<i64>().ok());
    match (start, ttl) {
        (Some(s), Some(t)) if (0..=604_800).contains(&t) => {
            if now_ms() / 1000 > s + t { err(403, "AccessDenied", "Request has expired") } else { Ok(()) }
        }
        _ => err(400, "AuthorizationQueryParametersError", "X-Amz-Date or X-Amz-Expires is missing or not valid"),
    }
}

pub(crate) async fn handle(
    store: &Arc<Store>,
    req: Request<Body>,
    query: Vec<(String, String)>,
    scope: Option<Scope>,
    request_id: &str,
) -> Response<Body> {
    let raw = req.uri().path().to_string();
    let result = async {
        check_presigned(&query)?;
        let (parts, body) = req.into_parts();
        let path = url_decode(&raw).ok_or_else(|| AwsError::new(400, "InvalidURI", "Couldn't parse the specified URI."))?;
        let path = path.strip_prefix('/').unwrap_or(&path);
        let host = header(&parts.headers, "host").unwrap_or("").to_ascii_lowercase();
        let (bucket, key) = match host_bucket(&host) {
            Some(b) => (b.to_string(), path.to_string()),
            None => {
                let (b, k) = path.split_once('/').unwrap_or((path, ""));
                (b.to_string(), k.to_string())
            }
        };
        let cx = Ctx {
            store: store.clone(),
            method: parts.method,
            bucket,
            key,
            query,
            headers: parts.headers,
            account: scope.as_ref().map_or("000000000000", |s| s.account()).into(),
            region: scope.map_or("us-east-1".into(), |s| s.region),
        };
        route(cx, body).await
    }
    .await;
    result.unwrap_or_else(|e: AwsError| {
        if e.status >= 500 {
            eprintln!("{} {raw}: {}", e.code, e.message);
        }
        e.s3_response(&raw, request_id)
    })
}

async fn route(cx: Ctx, body: Body) -> Result<Response<Body>> {
    if let Some(h) = cx.headers.keys().find(|h| h.as_str().contains("server-side-encryption-customer")) {
        return Err(AwsError::not_implemented(format!("Encryption with customer keys ({h})")));
    }
    let sub = SUBRESOURCES.iter().copied().find(|s| cx.q(s).is_some());
    let method = cx.method.as_str().to_string();
    if cx.bucket.is_empty() {
        return match (method.as_str(), sub) {
            ("GET", None) => list_buckets(&cx),
            _ => Err(AwsError::not_implemented("This S3 operation")),
        };
    }
    if cx.key.is_empty() {
        return match (method.as_str(), sub) {
            ("PUT", None) => create_bucket(&cx, body).await,
            ("HEAD", None) => {
                let b = cx.store.bucket(&cx.bucket)?;
                Ok(Response::builder().header("x-amz-bucket-region", b.region).body(Body::empty()).unwrap())
            }
            ("DELETE", None) => cx.store.delete_bucket(&cx.bucket).map(|_| empty(204)),
            ("GET", None) => list::objects(&cx, cx.q("list-type") == Some("2")),
            ("GET", Some("versions")) => list::versions(&cx),
            ("GET", Some("uploads")) => list::uploads(&cx),
            ("POST", None) if cx.q("delete").is_some() => delete_many(&cx, body).await,
            (_, Some(s)) => bucket_setting(&cx, &method, s, body).await,
            _ => Err(AwsError::not_implemented(format!("S3 {method} on a bucket"))),
        };
    }
    if cx.key.len() > 1024 {
        return err(400, "KeyTooLongError", "Your key is too long");
    }
    match (method.as_str(), sub) {
        ("GET" | "HEAD", None) => read(&cx).await,
        ("PUT", None) if cx.h("x-amz-copy-source").is_some() => copy(&cx).await,
        ("PUT", None) => put(&cx, body).await,
        ("DELETE", None) => {
            if cx.h("if-match").is_some() {
                return Err(AwsError::not_implemented("Conditional delete"));
            }
            let d = cx.delete(&cx.key, cx.version())?;
            let mut r = Response::builder().status(204);
            if let Some(v) = d.version_id {
                r = r.header("x-amz-version-id", v);
            }
            if d.delete_marker {
                r = r.header("x-amz-delete-marker", "true");
            }
            Ok(r.body(Body::empty()).unwrap())
        }
        ("POST", Some("uploads")) => create_upload(&cx),
        ("POST", Some("uploadId")) => complete_upload(&cx, body).await,
        // partNumber comes before uploadId in SUBRESOURCES, so it is what matched.
        ("PUT", Some("partNumber")) if cx.q("uploadId").is_some() => upload_part(&cx, body).await,
        ("GET", Some("uploadId")) => list_parts(&cx),
        ("DELETE", Some("uploadId")) => {
            let id = cx.q("uploadId").unwrap_or("");
            cx.store.upload(&cx.bucket, &cx.key, id)?;
            cx.store.finish_upload(&cx.bucket, id, None)?;
            Ok(empty(204))
        }
        ("POST", Some("restore")) => restore(&cx, body).await,
        (_, Some("tagging")) => object_tagging(&cx, &method, body).await,
        (_, s) => Err(AwsError::not_implemented(format!("S3 {method} object {}", s.unwrap_or("")))),
    }
}

// ---- buckets ----

fn list_buckets(cx: &Ctx) -> Result<Response<Body>> {
    let prefix = cx.q("prefix").unwrap_or("");
    let rows: String = cx
        .store
        .buckets()?
        .iter()
        .filter(|b| b.name.starts_with(prefix))
        .map(|b| format!("<Bucket>{}{}{}</Bucket>", tag("Name", &b.name), tag("CreationDate", iso(b.created)), tag("BucketRegion", &b.region)))
        .collect();
    Ok(xml_ok("ListAllMyBucketsResult", format!("{OWNER}<Buckets>{rows}</Buckets>")))
}

fn valid_bucket_name(n: &str) -> bool {
    let edge = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    (3..=63).contains(&n.len())
        && n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
        && edge(n.chars().next())
        && edge(n.chars().last())
        && !n.contains("..")
        && n.parse::<std::net::Ipv4Addr>().is_err()
}

async fn create_bucket(cx: &Ctx, body: Body) -> Result<Response<Body>> {
    if !valid_bucket_name(&cx.bucket) {
        return err(400, "InvalidBucketName", "The specified bucket is not valid.");
    }
    if cx.h("x-amz-bucket-object-lock-enabled") == Some("true") {
        return Err(AwsError::not_implemented("S3 Object Lock"));
    }
    let text = ingest::read_text(&cx.headers, body).await?;
    let mut region = cx.region.clone();
    if !text.trim().is_empty() {
        let doc = xml::parse(&text)?;
        if let Some(r) = child(doc.root_element(), "LocationConstraint").filter(|r| !r.is_empty()) {
            region = r.to_string();
        }
    }
    cx.store.create_bucket(&cx.bucket, &region)?;
    Ok(Response::builder().header("location", format!("/{}", cx.bucket)).body(Body::empty()).unwrap())
}

async fn bucket_setting(cx: &Ctx, method: &str, kind: &str, body: Body) -> Result<Response<Body>> {
    let bucket = cx.store.bucket(&cx.bucket)?;
    if let Some((_, missing)) = STORED.iter().find(|(k, _)| *k == kind) {
        return match method {
            "GET" => match cx.store.config(&cx.bucket, kind)? {
                Some(text) => {
                    let ct = if kind == "policy" { "application/json" } else { "application/xml" };
                    Ok(Response::builder().header("content-type", ct).body(Body::from(text)).unwrap())
                }
                None => err(404, missing, format!("The bucket has no {kind} configuration")),
            },
            "PUT" => {
                let text = ingest::read_text(&cx.headers, body).await?;
                if kind == "policy" {
                    if serde_json::from_str::<serde_json::Value>(&text).is_err() {
                        return err(400, "MalformedPolicy", "Policies must be valid JSON");
                    }
                } else {
                    xml::parse(&text)?;
                }
                cx.store.set_config(&cx.bucket, kind, Some(&text))?;
                Ok(empty(if matches!(kind, "policy" | "tagging") { 204 } else { 200 }))
            }
            "DELETE" => cx.store.set_config(&cx.bucket, kind, None).map(|_| empty(204)),
            _ => Err(AwsError::not_implemented(format!("S3 {method} bucket {kind}"))),
        };
    }
    match (method, kind) {
        ("GET", "location") => {
            let region = if bucket.region == "us-east-1" { "" } else { &bucket.region };
            Ok(xml_ok("LocationConstraint", region.into()))
        }
        ("GET", "versioning") => {
            let s = if bucket.versioning.is_empty() { String::new() } else { tag("Status", &bucket.versioning) };
            Ok(xml_ok("VersioningConfiguration", s))
        }
        ("PUT", "versioning") => {
            let text = ingest::read_text(&cx.headers, body).await?;
            let doc = xml::parse(&text)?;
            match child(doc.root_element(), "Status") {
                Some(s @ ("Enabled" | "Suspended")) => cx.store.set_versioning(&cx.bucket, s)?,
                _ => return err(400, "IllegalVersioningConfigurationException", "The versioning configuration specified in the request is invalid."),
            }
            Ok(empty(200))
        }
        // Reads that tools make while inspecting a bucket: report AWS's defaults.
        ("GET", "acl") => Ok(xml_ok("AccessControlPolicy", format!(
            "{OWNER}<AccessControlList><Grant><Grantee xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"CanonicalUser\">{OWNER_ID}</Grantee><Permission>FULL_CONTROL</Permission></Grant></AccessControlList>"
        ))),
        ("GET", "accelerate") => Ok(xml_ok("AccelerateConfiguration", String::new())),
        ("GET", "logging") => Ok(xml_ok("BucketLoggingStatus", String::new())),
        ("GET", "notification") => Ok(match cx.store.config(&cx.bucket, kind)? {
            Some(text) => Response::builder().header("content-type", "application/xml").body(Body::from(text)).unwrap(),
            None => xml_ok("NotificationConfiguration", String::new()),
        }),
        ("PUT", "notification") => {
            let text = ingest::read_text(&cx.headers, body).await?;
            notify::check(&cx.store, &cx.bucket, &text)?;
            cx.store.set_config(&cx.bucket, kind, Some(&text))?;
            Ok(empty(200))
        }
        ("GET", "requestPayment") => Ok(xml_ok("RequestPaymentConfiguration", tag("Payer", "BucketOwner"))),
        ("GET", "object-lock") => err(404, "ObjectLockConfigurationNotFoundError", "Object Lock configuration does not exist for this bucket"),
        ("GET", "replication") => err(404, "ReplicationConfigurationNotFoundError", "The replication configuration was not found"),
        ("GET", "website") => err(404, "NoSuchWebsiteConfiguration", "The specified bucket does not have a website configuration"),
        _ => Err(AwsError::not_implemented(format!("S3 {method} bucket {kind}"))),
    }
}

async fn delete_many(cx: &Ctx, body: Body) -> Result<Response<Body>> {
    cx.store.bucket(&cx.bucket)?;
    let text = ingest::read_text(&cx.headers, body).await?;
    let doc = xml::parse(&text)?;
    let quiet = child(doc.root_element(), "Quiet") == Some("true");
    let wanted: Vec<_> = elements(doc.root_element(), "Object").collect();
    if wanted.is_empty() || wanted.len() > 1000 {
        return err(400, "MalformedXML", "A delete request must name between 1 and 1000 objects");
    }
    let mut x = String::new();
    for o in wanted {
        let key = child(o, "Key").unwrap_or("");
        let version = child(o, "VersionId").filter(|v| !v.is_empty());
        match cx.delete(key, version) {
            Ok(_) if quiet => {}
            Ok(d) => {
                x += "<Deleted>";
                x += &tag("Key", key);
                if let Some(v) = version {
                    x += &tag("VersionId", v);
                }
                if d.delete_marker {
                    x += &tag("DeleteMarker", true);
                    x += &tag("DeleteMarkerVersionId", d.version_id.unwrap_or_default());
                }
                x += "</Deleted>";
            }
            Err(e) => x += &format!("<Error>{}{}{}</Error>", tag("Key", key), tag("Code", e.code), tag("Message", e.message)),
        }
    }
    Ok(xml_ok("DeleteResult", x))
}

// ---- writing objects ----

fn tags_from_header(h: &HeaderMap) -> Result<Vec<(String, String)>> {
    let tags = parse_form(header(h, "x-amz-tagging").unwrap_or(""))
        .ok_or_else(|| AwsError::new(400, "InvalidArgument", "The header 'x-amz-tagging' shall be encoded as UTF-8 then URLEncoded URL query parameters"))?;
    check_tags(tags)
}

fn check_tags(tags: Vec<(String, String)>) -> Result<Vec<(String, String)>> {
    if tags.len() > 10 {
        return err(400, "BadRequest", "Object tags cannot be greater than 10");
    }
    Ok(tags)
}

fn attrs_from(h: &HeaderMap) -> Result<Attrs> {
    if let Some(n) = h.keys().find(|n| n.as_str().starts_with("x-amz-object-lock")) {
        return Err(AwsError::not_implemented(format!("S3 Object Lock ({n})")));
    }
    let mut headers = BTreeMap::new();
    for (name, value) in h {
        let name = name.as_str();
        if !KEPT_HEADERS.contains(&name) && !name.starts_with("x-amz-meta-") {
            continue;
        }
        let mut value = String::from_utf8_lossy(value.as_bytes()).into_owned();
        if name == "content-encoding" {
            value = value.split(',').map(str::trim).filter(|e| *e != "aws-chunked").collect::<Vec<_>>().join(",");
            if value.is_empty() {
                continue;
            }
        }
        headers.insert(name.to_string(), value);
    }
    let class = header(h, "x-amz-storage-class").unwrap_or("STANDARD");
    if !STORAGE_CLASSES.contains(&class) {
        return err(400, "InvalidStorageClass", "The storage class you specified is not valid");
    }
    Ok(Attrs { headers, storage_class: class.into(), tags: tags_from_header(h)? })
}

fn write_cond(h: &HeaderMap) -> Result<WriteCond> {
    match header(h, "if-none-match") {
        None | Some("*") => Ok(WriteCond { if_none_match: h.contains_key("if-none-match"), if_match: header(h, "if-match").map(String::from) }),
        _ => Err(AwsError::not_implemented("If-None-Match with a value other than * on a write")),
    }
}

fn checksum_header(mut r: Builder, c: &Option<Checksum>) -> Builder {
    if let Some(c) = c {
        r = r.header(c.alg.header(), &c.value).header("x-amz-checksum-type", if c.full { "FULL_OBJECT" } else { "COMPOSITE" });
    }
    r
}

fn version_header(r: Builder, o: &Object) -> Builder {
    if o.version_id == "null" { r } else { r.header("x-amz-version-id", &o.version_id) }
}

fn quoted(etag: &str) -> String {
    format!("\"{etag}\"")
}

async fn put(cx: &Ctx, body: Body) -> Result<Response<Body>> {
    cx.store.bucket(&cx.bucket)?;
    let (attrs, cond) = (attrs_from(&cx.headers)?, write_cond(&cx.headers)?);
    let Ingested { blob, size, md5, checksum } = ingest::receive(&cx.store, &cx.headers, body, Alg::Crc64Nvme).await?;
    let o = Object { key: cx.key.clone(), size, etag: md5, attrs, checksum: Some(checksum), ..Default::default() };
    let o = cx.store.put(&cx.bucket, o, blob, &cond)?;
    cx.notify("ObjectCreated:Put", &o.key, Some(&o), Some(&o.version_id));
    let r = Response::builder().header("etag", quoted(&o.etag));
    Ok(checksum_header(version_header(r, &o), &o.checksum).body(Body::empty()).unwrap())
}

fn is_archived(o: &Object) -> bool {
    matches!(o.attrs.storage_class.as_str(), "GLACIER" | "DEEP_ARCHIVE") && o.restored_until.is_none_or(|t| t < now_ms())
}

/// Resolves `x-amz-copy-source` and checks its preconditions.
fn copy_source(cx: &Ctx) -> Result<(String, Object)> {
    let bad = || AwsError::new(400, "InvalidArgument", "Copy Source must mention the source bucket and key: sourcebucket/sourcekey");
    let raw = cx.h("x-amz-copy-source").unwrap_or("");
    let (path, version) = match raw.split_once("?versionId=") {
        Some((p, v)) => (p, Some(v)),
        None => (raw, None),
    };
    let path = url_decode(path).ok_or_else(bad)?;
    let (bucket, key) = path.trim_start_matches('/').split_once('/').filter(|(_, k)| !k.is_empty()).ok_or_else(bad)?;
    let o = cx.store.find(bucket, key, version)?;
    if o.delete_marker {
        return err(404, "NoSuchKey", "The specified key does not exist.");
    }
    if is_archived(&o) {
        return Err(archived());
    }
    let status = precondition(
        &o,
        cx.h("x-amz-copy-source-if-match"),
        cx.h("x-amz-copy-source-if-none-match"),
        cx.h("x-amz-copy-source-if-modified-since"),
        cx.h("x-amz-copy-source-if-unmodified-since"),
    );
    if status.is_some() {
        return err(412, "PreconditionFailed", "At least one of the pre-conditions you specified did not hold");
    }
    Ok((bucket.to_string(), o))
}

async fn copy(cx: &Ctx) -> Result<Response<Body>> {
    cx.store.bucket(&cx.bucket)?;
    let (src_bucket, src) = copy_source(cx)?;
    let mut attrs = attrs_from(&cx.headers)?;
    let replace = cx.h("x-amz-metadata-directive") == Some("REPLACE");
    let same = src_bucket == cx.bucket && src.key == cx.key && !cx.h("x-amz-copy-source").unwrap_or("").contains("?versionId=");
    let changes = ["x-amz-storage-class", "x-amz-server-side-encryption", "x-amz-website-redirect-location"];
    if same && !replace && !changes.iter().any(|h| cx.headers.contains_key(*h)) {
        return err(400, "InvalidRequest", "This copy request is illegal because it is trying to copy an object to itself without changing the object's metadata, storage class, website redirect location or encryption attributes.");
    }
    if !replace {
        let sent = std::mem::replace(&mut attrs.headers, src.attrs.headers.clone());
        for (k, v) in sent.into_iter().filter(|(k, _)| k.starts_with("x-amz-server-side") || k.starts_with("x-amz-website")) {
            attrs.headers.insert(k, v);
        }
    }
    if cx.h("x-amz-tagging-directive") != Some("REPLACE") {
        attrs.tags = src.attrs.tags.clone();
    }
    let kept = src.checksum.as_ref().map(|c| c.alg);
    let alg = ingest::requested_alg(&cx.headers).or(kept).unwrap_or(Alg::Crc64Nvme);
    let got = ingest::copy_range(&cx.store, &src.blob, 0, src.size, alg).await?;
    let o = Object { key: cx.key.clone(), size: got.size, etag: got.md5, attrs, checksum: Some(got.checksum), ..Default::default() };
    let o = cx.store.put(&cx.bucket, o, got.blob, &write_cond(&cx.headers)?)?;
    cx.notify("ObjectCreated:Copy", &o.key, Some(&o), Some(&o.version_id));
    let mut res = xml_ok("CopyObjectResult", tag("LastModified", iso(o.modified)) + &tag("ETag", quoted(&o.etag)) + &checksum_tags(&o.checksum));
    for (name, v) in [("x-amz-version-id", &o.version_id), ("x-amz-copy-source-version-id", &src.version_id)] {
        if v != "null" {
            res.headers_mut().insert(name, HeaderValue::from_str(v).unwrap());
        }
    }
    Ok(res)
}

fn checksum_tags(c: &Option<Checksum>) -> String {
    c.as_ref().map_or(String::new(), |c| {
        tag(&format!("Checksum{}", c.alg.name()), &c.value) + &tag("ChecksumType", if c.full { "FULL_OBJECT" } else { "COMPOSITE" })
    })
}

// ---- multipart ----

fn create_upload(cx: &Ctx) -> Result<Response<Body>> {
    cx.store.bucket(&cx.bucket)?;
    let alg = match cx.h("x-amz-checksum-algorithm") {
        Some(a) => Some(Alg::from_name(a).ok_or_else(|| AwsError::new(400, "InvalidRequest", "Checksum algorithm provided is unsupported."))?),
        None => None,
    };
    let full = match cx.h("x-amz-checksum-type") {
        Some("FULL_OBJECT") if matches!(alg, Some(Alg::Sha1 | Alg::Sha256)) => {
            return err(400, "InvalidRequest", "The FULL_OBJECT checksum type cannot be used with SHA algorithms.");
        }
        Some(t) => t == "FULL_OBJECT",
        None => matches!(alg, None | Some(Alg::Crc64Nvme)),
    };
    let id = cx.store.create_upload(&cx.bucket, &cx.key, &attrs_from(&cx.headers)?, alg, full)?;
    let mut res = xml_ok("InitiateMultipartUploadResult", tag("Bucket", &cx.bucket) + &tag("Key", &cx.key) + &tag("UploadId", id));
    if let Some(a) = alg {
        res.headers_mut().insert("x-amz-checksum-algorithm", HeaderValue::from_static(a.name()));
        res.headers_mut().insert("x-amz-checksum-type", HeaderValue::from_static(if full { "FULL_OBJECT" } else { "COMPOSITE" }));
    }
    Ok(res)
}

async fn upload_part(cx: &Ctx, body: Body) -> Result<Response<Body>> {
    let u = cx.store.upload(&cx.bucket, &cx.key, cx.q("uploadId").unwrap_or(""))?;
    let num = cx.q("partNumber").and_then(|n| n.parse::<u32>().ok()).filter(|n| (1..=10_000).contains(n))
        .ok_or_else(|| AwsError::new(400, "InvalidArgument", "Part number must be an integer between 1 and 10000, inclusive"))?;
    let default = u.alg.unwrap_or(Alg::Crc64Nvme);
    let is_copy = cx.h("x-amz-copy-source").is_some();
    let got = if is_copy {
        let (_, src) = copy_source(cx)?;
        let (start, len) = match cx.h("x-amz-copy-source-range") {
            None => (0, src.size),
            Some(r) => match parse_range(r, src.size) {
                Range::Part(a, b) => (a, b - a + 1),
                _ => return err(400, "InvalidArgument", "The x-amz-copy-source-range value must be of the form bytes=first-last and lie within the source object"),
            },
        };
        ingest::copy_range(&cx.store, &src.blob, start, len, default).await?
    } else {
        ingest::receive(&cx.store, &cx.headers, body, default).await?
    };
    let part = Part { num, size: got.size, etag: got.md5, blob: String::new(), checksum: Some(got.checksum), modified: now_ms() };
    let p = cx.store.put_part(&u.id, part, got.blob)?;
    if is_copy {
        return Ok(xml_ok("CopyPartResult", tag("LastModified", iso(p.modified)) + &tag("ETag", quoted(&p.etag))));
    }
    let mut r = Response::builder().header("etag", quoted(&p.etag));
    if let Some(c) = &p.checksum {
        r = r.header(c.alg.header(), &c.value);
    }
    Ok(r.body(Body::empty()).unwrap())
}

fn list_parts(cx: &Ctx) -> Result<Response<Body>> {
    let u = cx.store.upload(&cx.bucket, &cx.key, cx.q("uploadId").unwrap_or(""))?;
    let after = cx.q("part-number-marker").and_then(|n| n.parse::<u32>().ok()).unwrap_or(0);
    let max = cx.q("max-parts").and_then(|n| n.parse::<usize>().ok()).unwrap_or(1000).min(1000);
    let mut parts: Vec<_> = cx.store.parts(&u.id)?.into_iter().filter(|p| p.num > after).collect();
    let truncated = parts.len() > max;
    parts.truncate(max);
    let mut x = tag("Bucket", &cx.bucket) + &tag("Key", &cx.key) + &tag("UploadId", &u.id) + &tag("StorageClass", &u.attrs.storage_class)
        + &tag("PartNumberMarker", after) + &tag("MaxParts", max) + &tag("IsTruncated", truncated);
    if let Some(p) = parts.last() {
        x += &tag("NextPartNumberMarker", p.num);
    }
    for p in &parts {
        let sum = p.checksum.as_ref().map_or(String::new(), |c| tag(&format!("Checksum{}", c.alg.name()), &c.value));
        x += &format!(
            "<Part>{}{}{}{}{sum}</Part>",
            tag("PartNumber", p.num), tag("LastModified", iso(p.modified)), tag("ETag", quoted(&p.etag)), tag("Size", p.size)
        );
    }
    Ok(xml_ok("ListPartsResult", x))
}

async fn complete_upload(cx: &Ctx, body: Body) -> Result<Response<Body>> {
    let u = cx.store.upload(&cx.bucket, &cx.key, cx.q("uploadId").unwrap_or(""))?;
    let text = ingest::read_text(&cx.headers, body).await?;
    let wanted: Vec<(u32, String)> = {
        let doc = xml::parse(&text)?;
        elements(doc.root_element(), "Part")
            .map(|p| Some((child(p, "PartNumber")?.trim().parse().ok()?, child(p, "ETag")?.trim().trim_matches('"').to_string())))
            .collect::<Option<_>>()
            .ok_or_else(|| AwsError::new(400, "MalformedXML", "Each part needs a PartNumber and an ETag"))?
    };
    if wanted.is_empty() {
        return err(400, "MalformedXML", "You must specify at least one part");
    }
    if wanted.windows(2).any(|w| w[0].0 >= w[1].0) {
        return err(400, "InvalidPartOrder", "The list of parts was not in ascending order. The parts list must be specified in order by part number.");
    }
    let mut have: BTreeMap<u32, Part> = cx.store.parts(&u.id)?.into_iter().map(|p| (p.num, p)).collect();
    let mut parts = vec![];
    for (num, etag) in wanted {
        match have.remove(&num) {
            Some(p) if p.etag == etag => parts.push(p),
            _ => return err(400, "InvalidPart", "One or more of the specified parts could not be found. The part may not have been uploaded, or the specified entity tag may not match the part's entity tag."),
        }
    }
    if parts[..parts.len() - 1].iter().any(|p| p.size < MIN_PART) {
        return err(400, "EntityTooSmall", "Your proposed upload is smaller than the minimum allowed size");
    }

    let mut etag = Md5::new();
    for p in &parts {
        etag.update(hex::decode(&p.etag).unwrap_or_default());
    }
    let etag = format!("{}-{}", hex::encode(etag.finalize()), parts.len());
    let alg = u.alg.unwrap_or(Alg::Crc64Nvme);
    let composite = if u.full_checksum {
        None
    } else {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let mut h = Hasher::new(alg);
        for p in &parts {
            match &p.checksum {
                Some(c) if c.alg == alg => h.update(&STANDARD.decode(&c.value).unwrap_or_default()),
                _ => return err(400, "InvalidRequest", format!("The upload was created using a {} checksum, but a part was uploaded with a different one.", alg.name())),
            }
        }
        Some(Checksum { alg, value: format!("{}-{}", h.finish(), parts.len()), full: false })
    };

    let store = cx.store.clone();
    let paths: Vec<_> = parts.iter().map(|p| store.blob_path(&p.blob)).collect();
    let blob = store.new_blob();
    let hash_all = composite.is_none();
    let (blob, full) = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
        use std::io::{Read, Write};
        let mut out = std::fs::File::create(&blob.path)?;
        let mut h = Hasher::new(alg);
        let mut buf = vec![0; 1 << 20];
        for p in paths {
            let mut f = std::fs::File::open(p)?;
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                if hash_all {
                    h.update(&buf[..n]);
                }
                out.write_all(&buf[..n])?;
            }
        }
        Ok((blob, h.finish()))
    })
    .await??;
    let checksum = composite.unwrap_or(Checksum { alg, value: full, full: true });
    if let Some(want) = ALL.iter().find_map(|a| cx.h(a.header()).filter(|_| *a == alg))
        && want != checksum.value
    {
        return err(400, "BadDigest", format!("The {} you specified did not match the calculated checksum.", alg.name()));
    }

    let size = parts.iter().map(|p| p.size).sum();
    let o = Object { key: cx.key.clone(), size, etag, attrs: u.attrs, checksum: Some(checksum), ..Default::default() };
    let o = cx.store.finish_upload(&cx.bucket, &u.id, Some((o, blob, write_cond(&cx.headers)?)))?.expect("an object was published");
    cx.notify("ObjectCreated:CompleteMultipartUpload", &o.key, Some(&o), Some(&o.version_id));
    let mut res = xml_ok("CompleteMultipartUploadResult", tag("Location", format!("/{}/{}", cx.bucket, crate::util::url_encode(&cx.key)))
        + &tag("Bucket", &cx.bucket) + &tag("Key", &cx.key) + &tag("ETag", quoted(&o.etag)) + &checksum_tags(&o.checksum));
    if o.version_id != "null" {
        res.headers_mut().insert("x-amz-version-id", HeaderValue::from_str(&o.version_id).unwrap());
    }
    Ok(res)
}

// ---- reading objects ----

#[derive(Debug, PartialEq)]
enum Range {
    Whole,
    Part(u64, u64),
    Unsatisfiable,
}

fn parse_range(s: &str, size: u64) -> Range {
    let Some((a, b)) = s.strip_prefix("bytes=").and_then(|r| r.split_once('-')) else { return Range::Whole };
    match (a.trim().parse::<u64>(), b.trim().parse::<u64>()) {
        (Ok(a), Ok(b)) if a > b => Range::Whole,
        (Ok(a), _) if (b.is_empty() || b.trim().parse::<u64>().is_ok()) && a >= size => Range::Unsatisfiable,
        (Ok(a), Ok(b)) => Range::Part(a, b.min(size - 1)),
        (Ok(a), Err(_)) if b.is_empty() => Range::Part(a, size - 1),
        (Err(_), Ok(n)) if a.is_empty() => {
            if n == 0 || size == 0 { Range::Unsatisfiable } else { Range::Part(size - n.min(size), size - 1) }
        }
        _ => Range::Whole,
    }
}

fn etag_matches(list: &str, etag: &str) -> bool {
    list.split(',').map(|e| e.trim().trim_start_matches("W/").trim_matches('"')).any(|e| e == "*" || e == etag)
}

/// Returns 304 or 412 when a conditional request should not go ahead.
fn precondition(o: &Object, matches: Option<&str>, none: Option<&str>, since: Option<&str>, unmodified: Option<&str>) -> Option<u16> {
    let modified = o.modified / 1000;
    if let Some(m) = matches {
        if !etag_matches(m, &o.etag) {
            return Some(412);
        }
    } else if unmodified.and_then(parse_http_date).is_some_and(|t| modified > t) {
        return Some(412);
    }
    if let Some(n) = none {
        if etag_matches(n, &o.etag) {
            return Some(304);
        }
    } else if since.and_then(parse_http_date).is_some_and(|t| modified <= t) {
        return Some(304);
    }
    None
}

fn archived() -> AwsError {
    AwsError::new(403, "InvalidObjectState", "The operation is not valid for the object's storage class")
}

async fn read(cx: &Ctx) -> Result<Response<Body>> {
    let o = cx.store.find(&cx.bucket, &cx.key, cx.version())?;
    if o.delete_marker {
        let named = cx.version().is_some();
        let e = if named {
            AwsError::new(405, "MethodNotAllowed", "The specified method is not allowed against this resource.")
        } else {
            AwsError::new(404, "NoSuchKey", "The specified key does not exist.")
        };
        let mut r = e.s3_response(&cx.key, "");
        r.headers_mut().insert("x-amz-delete-marker", HeaderValue::from_static("true"));
        r.headers_mut().insert("x-amz-version-id", HeaderValue::from_str(&o.version_id).unwrap());
        return Ok(r);
    }
    let head = cx.method == Method::HEAD;
    match precondition(&o, cx.h("if-match"), cx.h("if-none-match"), cx.h("if-modified-since"), cx.h("if-unmodified-since")) {
        Some(304) => {
            let r = Response::builder().status(304).header("etag", quoted(&o.etag)).header("last-modified", http_date(o.modified));
            return Ok(r.body(Body::empty()).unwrap());
        }
        Some(_) => return err(412, "PreconditionFailed", "At least one of the pre-conditions you specified did not hold"),
        None => {}
    }
    if !head && is_archived(&o) {
        return Err(archived());
    }

    let (status, start, len) = match cx.h("range").map_or(Range::Whole, |r| parse_range(r, o.size)) {
        Range::Whole => (200, 0, o.size),
        Range::Part(a, b) => (206, a, b - a + 1),
        Range::Unsatisfiable => return err(416, "InvalidRange", "The requested range is not satisfiable"),
    };
    let mut r = Response::builder()
        .status(status)
        .header("accept-ranges", "bytes")
        .header("content-length", len)
        .header("etag", quoted(&o.etag))
        .header("last-modified", http_date(o.modified));
    if status == 206 {
        r = r.header("content-range", format!("bytes {start}-{}/{}", start + len - 1, o.size));
    }
    if o.attrs.storage_class != "STANDARD" {
        r = r.header("x-amz-storage-class", &o.attrs.storage_class);
    }
    if let Some(t) = o.restored_until.filter(|t| *t > now_ms()) {
        r = r.header("x-amz-restore", format!("ongoing-request=\"false\", expiry-date=\"{}\"", http_date(t)));
    }
    if !o.attrs.tags.is_empty() {
        r = r.header("x-amz-tagging-count", o.attrs.tags.len());
    }
    // A checksum describes the whole object, so it would be wrong on a range.
    if cx.h("x-amz-checksum-mode").is_some_and(|m| m.eq_ignore_ascii_case("ENABLED")) && status == 200 {
        r = checksum_header(r, &o.checksum);
    }
    let mut res = version_header(r, &o).body(Body::empty()).unwrap();
    let h = res.headers_mut();
    h.insert("content-type", HeaderValue::from_static("binary/octet-stream"));
    let overrides = ["cache-control", "content-disposition", "content-encoding", "content-language", "content-type", "expires"]
        .into_iter()
        .filter_map(|n| Some((n, cx.q(&format!("response-{n}"))?)));
    for (name, value) in o.attrs.headers.iter().map(|(k, v)| (k.as_str(), v.as_str())).chain(overrides) {
        if let (Ok(n), Ok(v)) = (HeaderName::try_from(name), HeaderValue::from_bytes(value.as_bytes())) {
            h.insert(n, v);
        }
    }
    if !head {
        let mut f = tokio::fs::File::open(cx.store.blob_path(&o.blob)).await?;
        if start > 0 {
            f.seek(std::io::SeekFrom::Start(start)).await?;
        }
        *res.body_mut() = Body::from_stream(tokio_util::io::ReaderStream::with_capacity(f.take(len), 128 * 1024));
    }
    Ok(res)
}

// ---- tagging and restore ----

async fn object_tagging(cx: &Ctx, method: &str, body: Body) -> Result<Response<Body>> {
    let o = cx.store.find(&cx.bucket, &cx.key, cx.version())?;
    if o.delete_marker {
        return err(404, "NoSuchKey", "The specified key does not exist.");
    }
    match method {
        "GET" => {
            let tags: String = o.attrs.tags.iter().map(|(k, v)| format!("<Tag>{}{}</Tag>", tag("Key", k), tag("Value", v))).collect();
            Ok(xml_ok("Tagging", format!("<TagSet>{tags}</TagSet>")))
        }
        "PUT" => {
            let text = ingest::read_text(&cx.headers, body).await?;
            let tags = {
                let doc = xml::parse(&text)?;
                elements(doc.root_element(), "Tag")
                    .map(|t| (child(t, "Key").unwrap_or("").to_string(), child(t, "Value").unwrap_or("").to_string()))
                    .collect()
            };
            cx.store.set_tags(&cx.bucket, &o, check_tags(tags)?)?;
            cx.notify("ObjectTagging:Put", &o.key, Some(&o), Some(&o.version_id));
            Ok(empty(200))
        }
        "DELETE" => {
            cx.store.set_tags(&cx.bucket, &o, vec![])?;
            cx.notify("ObjectTagging:Delete", &o.key, Some(&o), Some(&o.version_id));
            Ok(empty(204))
        }
        _ => Err(AwsError::not_implemented(format!("S3 {method} object tagging"))),
    }
}

/// Restores finish immediately here; on AWS they take minutes to hours.
async fn restore(cx: &Ctx, body: Body) -> Result<Response<Body>> {
    let o = cx.store.find(&cx.bucket, &cx.key, cx.version())?;
    if o.delete_marker {
        return err(404, "NoSuchKey", "The specified key does not exist.");
    }
    if !matches!(o.attrs.storage_class.as_str(), "GLACIER" | "DEEP_ARCHIVE") {
        return err(403, "InvalidObjectState", "Restore is not allowed for the object's current storage class");
    }
    let text = ingest::read_text(&cx.headers, body).await?;
    let days = child(xml::parse(&text)?.root_element(), "Days").and_then(|d| d.trim().parse::<i64>().ok()).filter(|d| (1..=36_500).contains(d))
        .ok_or_else(|| AwsError::new(400, "MalformedXML", "Days must be a positive number"))?;
    let already = !is_archived(&o);
    cx.store.set_restored(&cx.bucket, &o, now_ms() + days * 86_400_000)?;
    if !already {
        // Restores finish at once here.
        for e in ["ObjectRestore:Post", "ObjectRestore:Completed"] {
            cx.notify(e, &o.key, Some(&o), Some(&o.version_id));
        }
    }
    Ok(empty(if already { 200 } else { 202 }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-3", 10), Range::Part(0, 3));
        assert_eq!(parse_range("bytes=5-", 10), Range::Part(5, 9));
        assert_eq!(parse_range("bytes=-3", 10), Range::Part(7, 9));
        assert_eq!(parse_range("bytes=-30", 10), Range::Part(0, 9));
        assert_eq!(parse_range("bytes=2-99", 10), Range::Part(2, 9));
        assert_eq!(parse_range("bytes=10-", 10), Range::Unsatisfiable);
        assert_eq!(parse_range("bytes=0-0", 0), Range::Unsatisfiable);
        assert_eq!(parse_range("bytes=0-", 0), Range::Unsatisfiable);
        assert_eq!(parse_range("bytes=5-2", 10), Range::Whole);
        assert_eq!(parse_range("items=1-2", 10), Range::Whole);
    }

    #[test]
    fn hosts() {
        assert_eq!(host_bucket("pics.s3.localhost:4566"), Some("pics"));
        assert_eq!(host_bucket("my.pics.s3.us-west-2.localhost"), Some("my.pics"));
        assert_eq!(host_bucket("pics.localhost:4566"), Some("pics"));
        assert_eq!(host_bucket("pics.host.docker.internal:4566"), Some("pics"));
        for path_style in ["host.docker.internal:4566", "localhost:4566", "127.0.0.1:4566", "s3.localhost", "s3.us-east-1.localhost:4566"] {
            assert_eq!(host_bucket(path_style), None, "{path_style}");
        }
    }

    #[test]
    fn bucket_names() {
        assert!(valid_bucket_name("my-bucket.1"));
        for bad in ["ab", "Upper", "-x-y", "a..b", "192.168.0.1", "under_score"] {
            assert!(!valid_bucket_name(bad), "{bad}");
        }
    }
}
