//! Where a distributed map reads its items from, and where it writes its results.
use super::{Fail, run::Run};
use serde_json::{Map, Value, json};

fn fail(m: impl Into<String>) -> Fail {
    Fail::new("States.ItemReaderFailed", m)
}

pub fn read(run: &Run, r: &Value) -> Result<Vec<Value>, Fail> {
    let p = if r["Arguments"].is_null() { &r["Parameters"] } else { &r["Arguments"] };
    let c = &r["ReaderConfig"];
    let most = c["MaxItems"].as_u64().map_or(usize::MAX, |n| n as usize);
    let store = &run.sfn.s3;
    let bucket = p["Bucket"].as_str().ok_or_else(|| fail("The ItemReader needs a 'Bucket'"))?;
    if r["Resource"].as_str().is_some_and(|r| r.ends_with("listObjectsV2")) {
        store.bucket(bucket).map_err(|e| fail(e.message))?;
        let (prefix, mut out) = (p["Prefix"].as_str().unwrap_or(""), vec![]);
        store.walk(bucket, prefix, |o| {
            if !o.key.starts_with(prefix) || out.len() >= most { return false }
            out.push(json!({"Etag": format!("\"{}\"", o.etag.trim_matches('"')), "Key": o.key, "LastModified": o.modified as f64 / 1000.0, "Size": o.size, "StorageClass": if o.attrs.storage_class.is_empty() { "STANDARD" } else { &o.attrs.storage_class }}));
            true
        }).map_err(|e| fail(e.message))?;
        return Ok(out);
    }
    let key = p["Key"].as_str().ok_or_else(|| fail("The ItemReader needs a 'Key'"))?;
    let o = store.find(bucket, key, p["VersionId"].as_str()).map_err(|e| fail(format!("{key}: {}", e.message)))?;
    let body = std::fs::read(store.blob_path(&o.blob)).map_err(|e| fail(e.to_string()))?;
    let body = String::from_utf8_lossy(&body);
    let body = body.trim_start_matches('\u{feff}');
    let mut out: Vec<Value> = match c["InputType"].as_str().unwrap_or("JSON") {
        "JSONL" => body.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).map_err(|e| fail(format!("{key} has a line that is not JSON: {e}")))).collect::<Result<_, _>>()?,
        "CSV" => {
            let by = match c["CSVDelimiter"].as_str() { Some("PIPE") => '|', Some("SEMICOLON") => ';', Some("SPACE") => ' ', Some("TAB") => '\t', _ => ',' };
            let mut rows = csv(body, by).into_iter();
            let heads: Vec<String> = if c["CSVHeaderLocation"] == "GIVEN" { c["CSVHeaders"].as_array().into_iter().flatten().filter_map(|h| h.as_str().map(String::from)).collect() } else { rows.next().unwrap_or_default() };
            rows.map(|r| Value::Object(heads.iter().enumerate().map(|(i, h)| (h.clone(), json!(r.get(i).map_or("", String::as_str)))).collect::<Map<_, _>>())).collect()
        }
        _ => match serde_json::from_str(body).map_err(|e| fail(format!("{key} is not JSON: {e}")))? {
            Value::Array(a) => a,
            Value::Object(o) => o.into_iter().map(|(k, v)| json!({"Key": k, "Value": v})).collect(),
            _ => return Err(fail(format!("{key} must hold a JSON array or object"))),
        },
    };
    out.truncate(most);
    Ok(out)
}

/// CSV with quoted fields, in which `""` is a quote.
fn csv(s: &str, by: char) -> Vec<Vec<String>> {
    let (mut rows, mut row, mut field, mut quoted) = (vec![], vec![], String::new(), false);
    let mut c = s.chars().peekable();
    while let Some(x) = c.next() {
        match x {
            '"' if quoted && c.peek() == Some(&'"') => { field.push('"'); c.next(); }
            '"' if quoted => quoted = false,
            '"' if field.is_empty() => quoted = true,
            '\n' if !quoted => { row.push(std::mem::take(&mut field)); rows.push(std::mem::take(&mut row)) }
            '\r' if !quoted => {}
            x if x == by && !quoted => row.push(std::mem::take(&mut field)),
            x => field.push(x),
        }
    }
    if !field.is_empty() || !row.is_empty() { row.push(field); rows.push(row) }
    rows.retain(|r: &Vec<String>| r.len() > 1 || !r[0].is_empty());
    rows
}

/// Writes one file for each outcome, and a manifest that names them.
pub async fn write(run: &Run, w: &Value, map_arn: &str, id: &str, results: &[Value]) -> Result<Value, Fail> {
    let p = if w["Arguments"].is_null() { &w["Parameters"] } else { &w["Arguments"] };
    let bad = |m: String| Fail::new("States.ResultWriterFailed", m);
    let bucket = p["Bucket"].as_str().ok_or_else(|| bad("The ResultWriter needs a 'Bucket'".into()))?;
    let folder = format!("{}{id}", p["Prefix"].as_str().filter(|p| !p.is_empty()).map_or(String::new(), |p| format!("{}/", p.trim_end_matches('/'))));
    let put = |key: String, body: String| async move {
        let path = format!("/{bucket}/{}", key.split('/').map(crate::util::url_encode).collect::<Vec<_>>().join("/"));
        let r = run.sfn.own.request("s3", &run.region, &run.account, "PUT", &path, &[("content-type", "application/json".into())], body).await.map_err(bad)?;
        if r.status >= 300 { Err(bad(format!("{bucket}/{key} could not be written: {}", String::from_utf8_lossy(&r.body)))) } else { Ok(()) }
    };
    let mut files = json!({"FAILED": [], "PENDING": [], "SUCCEEDED": []});
    for (name, good) in [("SUCCEEDED", true), ("FAILED", false)] {
        let some: Vec<Value> = results.iter().filter(|r| (r["status"] == "SUCCEEDED") == good).map(|r| crate::sfn::task::recase(crate::sfn::public(r.clone()), true)).collect();
        if some.is_empty() { continue }
        let (key, body) = (format!("{folder}/{name}_0.json"), json!(some).to_string());
        files[name] = json!([{"Key": key, "Size": body.len()}]);
        put(key, body).await?;
    }
    let key = format!("{folder}/manifest.json");
    put(key.clone(), json!({"DestinationBucket": bucket, "MapRunArn": map_arn, "ResultFiles": files}).to_string()).await?;
    Ok(json!({"MapRunArn": map_arn, "ResultWriterDetails": {"Bucket": bucket, "Key": key}}))
}

#[cfg(test)]
mod tests {
    #[test]
    fn csv() {
        assert_eq!(super::csv("a,b\r\n\"x, \"\"y\"\"\",2\n\n3,", ','), [["a", "b"], ["x, \"y\"", "2"], ["3", ""]]);
    }
}
