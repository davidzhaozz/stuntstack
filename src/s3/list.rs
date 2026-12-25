//! ListObjects, ListObjectsV2 and ListObjectVersions.
use super::{Ctx, OWNER, OWNER_ID, xml_ok};
use crate::{
    error::{AwsError, Result, err},
    util::{iso, url_encode},
    xml::tag,
};
use axum::{body::Body, http::Response};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

fn max_keys(cx: &Ctx) -> Result<usize> {
    match cx.q("max-keys") {
        None | Some("") => Ok(1000),
        Some(n) => n
            .parse::<usize>()
            .map(|n| n.min(1000))
            .map_err(|_| AwsError::new(400, "InvalidArgument", "Provided max-keys not an integer or within integer range")),
    }
}

/// The common prefix a key rolls up into, if the listing has a delimiter.
fn rollup(key: &str, prefix: &str, delimiter: &str) -> Option<String> {
    if delimiter.is_empty() {
        return None;
    }
    let rest = &key[prefix.len()..];
    rest.find(delimiter).map(|i| key[..prefix.len() + i + delimiter.len()].to_string())
}

fn storage_class(s: &str) -> &str {
    if s.is_empty() { "STANDARD" } else { s }
}

fn checksum_xml(o: &super::store::Object) -> String {
    o.checksum.as_ref().map_or(String::new(), |c| {
        tag("ChecksumAlgorithm", c.alg.name()) + &tag("ChecksumType", if c.full { "FULL_OBJECT" } else { "COMPOSITE" })
    })
}

pub fn objects(cx: &Ctx, v2: bool) -> Result<Response<Body>> {
    cx.store.bucket(&cx.bucket)?;
    let max = max_keys(cx)?;
    let prefix = cx.q("prefix").unwrap_or("");
    let delimiter = cx.q("delimiter").unwrap_or("");
    let token = cx.q("continuation-token");
    let after = match (v2, token) {
        (true, Some(t)) => URL_SAFE_NO_PAD
            .decode(t)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .ok_or_else(|| AwsError::new(400, "InvalidArgument", "The continuation token provided is incorrect"))?,
        (true, None) => cx.q("start-after").unwrap_or("").to_string(),
        (false, _) => cx.q("marker").unwrap_or("").to_string(),
    };
    // Resuming from a common prefix means skipping everything inside it.
    let skip_prefix = !delimiter.is_empty() && after.ends_with(delimiter) && after.starts_with(prefix) && after.len() > prefix.len();
    let enc = |s: &str| if cx.q("encoding-type") == Some("url") { url_encode(s) } else { s.to_string() };
    let owner = !v2 || cx.q("fetch-owner") == Some("true");

    let (mut contents, mut prefixes) = (String::new(), String::new());
    let (mut count, mut last, mut truncated) = (0, String::new(), false);
    if max > 0 {
        cx.store.walk(&cx.bucket, prefix.max(after.as_str()), |o| {
            if !o.key.starts_with(prefix) {
                return o.key.as_str() < prefix;
            }
            if o.key <= after || (skip_prefix && o.key.starts_with(&after)) {
                return true;
            }
            let common = rollup(&o.key, prefix, delimiter);
            if common.as_ref() == Some(&last) {
                return true;
            }
            if count == max {
                truncated = true;
                return false;
            }
            count += 1;
            if let Some(p) = common {
                prefixes += &format!("<CommonPrefixes>{}</CommonPrefixes>", tag("Prefix", enc(&p)));
                last = p;
            } else {
                contents += &format!(
                    "<Contents>{}{}{}{}{}{}{}</Contents>",
                    tag("Key", enc(&o.key)), tag("LastModified", iso(o.modified)), tag("ETag", format!("\"{}\"", o.etag)),
                    checksum_xml(&o), tag("Size", o.size), tag("StorageClass", storage_class(&o.attrs.storage_class)),
                    if owner { OWNER } else { "" }
                );
                last = o.key;
            }
            true
        })?;
    }

    let mut x = tag("Name", &cx.bucket) + &tag("Prefix", enc(prefix)) + &tag("MaxKeys", max) + &tag("IsTruncated", truncated);
    if !delimiter.is_empty() {
        x += &tag("Delimiter", enc(delimiter));
    }
    if let Some(e) = cx.q("encoding-type") {
        x += &tag("EncodingType", e);
    }
    if v2 {
        x += &tag("KeyCount", count);
        if let Some(s) = cx.q("start-after") {
            x += &tag("StartAfter", enc(s));
        }
        if let Some(t) = token {
            x += &tag("ContinuationToken", t);
        }
        if truncated {
            x += &tag("NextContinuationToken", URL_SAFE_NO_PAD.encode(&last));
        }
    } else {
        x += &tag("Marker", enc(&after));
        if truncated && !delimiter.is_empty() {
            x += &tag("NextMarker", enc(&last));
        }
    }
    Ok(xml_ok("ListBucketResult", x + &contents + &prefixes))
}

pub fn versions(cx: &Ctx) -> Result<Response<Body>> {
    cx.store.bucket(&cx.bucket)?;
    let max = max_keys(cx)?;
    let prefix = cx.q("prefix").unwrap_or("");
    let delimiter = cx.q("delimiter").unwrap_or("");
    let key_marker = cx.q("key-marker").unwrap_or("");
    let version_marker = cx.q("version-id-marker").filter(|v| !v.is_empty());
    if version_marker.is_some() && key_marker.is_empty() {
        return err(400, "InvalidArgument", "A version-id marker cannot be specified without a key marker.");
    }
    let skip_prefix = !delimiter.is_empty() && key_marker.ends_with(delimiter) && key_marker.len() > prefix.len() && version_marker.is_none();
    let enc = |s: &str| if cx.q("encoding-type") == Some("url") { url_encode(s) } else { s.to_string() };

    let (mut items, mut prefixes) = (String::new(), String::new());
    let (mut count, mut truncated, mut passed_marker) = (0, false, false);
    let (mut last_key, mut last_version) = (String::new(), None);
    if max > 0 {
        cx.store.walk_versions(&cx.bucket, prefix.max(key_marker), |o, latest| {
            if !o.key.starts_with(prefix) {
                return o.key.as_str() < prefix;
            }
            if skip_prefix && o.key.starts_with(key_marker) {
                return true;
            }
            if !key_marker.is_empty() && o.key == key_marker {
                let skip = !passed_marker;
                passed_marker |= version_marker == Some(&o.version_id);
                if skip {
                    return true;
                }
            }
            let common = rollup(&o.key, prefix, delimiter);
            if common.as_ref() == Some(&last_key) {
                return true;
            }
            if count == max {
                truncated = true;
                return false;
            }
            count += 1;
            if let Some(p) = common {
                prefixes += &format!("<CommonPrefixes>{}</CommonPrefixes>", tag("Prefix", enc(&p)));
                (last_key, last_version) = (p, None);
                return true;
            }
            let head = tag("Key", enc(&o.key)) + &tag("VersionId", &o.version_id) + &tag("IsLatest", latest) + &tag("LastModified", iso(o.modified)) + OWNER;
            items += &if o.delete_marker {
                format!("<DeleteMarker>{head}</DeleteMarker>")
            } else {
                format!(
                    "<Version>{head}{}{}{}{}</Version>",
                    tag("ETag", format!("\"{}\"", o.etag)), checksum_xml(&o), tag("Size", o.size),
                    tag("StorageClass", storage_class(&o.attrs.storage_class))
                )
            };
            (last_key, last_version) = (o.key, Some(o.version_id));
            true
        })?;
    }
    let mut x = tag("Name", &cx.bucket) + &tag("Prefix", enc(prefix)) + &tag("KeyMarker", enc(key_marker))
        + &tag("VersionIdMarker", version_marker.unwrap_or("")) + &tag("MaxKeys", max) + &tag("IsTruncated", truncated);
    if !delimiter.is_empty() {
        x += &tag("Delimiter", enc(delimiter));
    }
    if let Some(e) = cx.q("encoding-type") {
        x += &tag("EncodingType", e);
    }
    if truncated {
        x += &tag("NextKeyMarker", enc(&last_key));
        if let Some(v) = &last_version {
            x += &tag("NextVersionIdMarker", v);
        }
    }
    Ok(xml_ok("ListVersionsResult", x + &items + &prefixes))
}

pub fn uploads(cx: &Ctx) -> Result<Response<Body>> {
    cx.store.bucket(&cx.bucket)?;
    let prefix = cx.q("prefix").unwrap_or("");
    let enc = |s: &str| if cx.q("encoding-type") == Some("url") { url_encode(s) } else { s.to_string() };
    let mut x = tag("Bucket", &cx.bucket) + &tag("Prefix", enc(prefix)) + &tag("IsTruncated", false);
    if let Some(e) = cx.q("encoding-type") {
        x += &tag("EncodingType", e);
    }
    for u in cx.store.uploads(&cx.bucket)?.iter().filter(|u| u.key.starts_with(prefix)) {
        x += &format!(
            "<Upload>{}{}{}{}<Initiator>{OWNER_ID}</Initiator>{OWNER}</Upload>",
            tag("Key", enc(&u.key)), tag("UploadId", &u.id), tag("Initiated", iso(u.created)),
            tag("StorageClass", storage_class(&u.attrs.storage_class))
        );
    }
    Ok(xml_ok("ListMultipartUploadsResult", x))
}
