//! Creates the resources a project expects, by calling the same APIs an SDK would.
//! Anything that already exists is left alone, so restarts never undo your changes.
use crate::{Scope, dynamo::Dynamo, iam::Iam, secrets::Secrets, ssm::Ssm, s3::{self, store::Store}, sqs::Sqs};
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, sync::Arc};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Seed {
    #[serde(default)]
    s3: S3,
    #[serde(default)]
    sqs: Queues,
    #[serde(default)]
    dynamodb: Tables,
    /// Each entry has the same fields as CreateSecret.
    #[serde(default)]
    secretsmanager: Vec<Value>,
    /// Each entry has the same fields as PutParameter.
    #[serde(default)]
    ssm: Vec<Value>,
    #[serde(default)]
    iam: Roles,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Roles {
    /// The same fields as CreateRole. The trust policy may be left out.
    #[serde(default)]
    roles: Vec<Value>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct S3 {
    #[serde(default)]
    buckets: Vec<Bucket>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Tables {
    /// The same fields as CreateTable, plus "Items" in DynamoDB's JSON format.
    #[serde(default)]
    tables: Vec<Value>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Queues {
    /// Created in order, so list a dead-letter queue before the queue that uses it.
    #[serde(default)]
    queues: Vec<Queue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Queue {
    name: String,
    #[serde(default)]
    attributes: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bucket {
    name: String,
    #[serde(default)]
    versioning: bool,
    #[serde(default)]
    objects: Vec<Object>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Object {
    key: String,
    body: Option<String>,
    /// Path to a file, relative to the seed file.
    file: Option<String>,
    content_type: Option<String>,
    #[serde(default)]
    metadata: BTreeMap<String, String>,
}

async fn call(store: &Arc<Store>, req: Request<Body>) -> Result<(), String> {
    let what = format!("{} {}", req.method(), req.uri());
    let query = crate::util::parse_form(req.uri().query().unwrap_or("")).unwrap_or_default();
    let res = s3::handle(store, req, query, None, "seed").await;
    if res.status().is_success() {
        return Ok(());
    }
    let body = to_bytes(res.into_body(), 1 << 20).await.unwrap_or_default();
    Err(format!("{what} failed: {}", String::from_utf8_lossy(&body)))
}

pub async fn apply(store: &Arc<Store>, sqs: &Sqs, dynamo: &Dynamo, (secrets, ssm, iam): (&Secrets, &Ssm, &Iam), path: &Path) -> Result<(), String> {
    let text = tokio::fs::read_to_string(path).await.map_err(|e| e.to_string())?;
    let seed: Seed = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let folder = path.parent().unwrap_or(Path::new("."));
    for b in seed.s3.buckets {
        if store.bucket(&b.name).is_err() {
            let bad = |e: axum::http::Error| e.to_string();
            call(store, Request::put(format!("/{}", b.name)).body(Body::empty()).map_err(bad)?).await?;
            if b.versioning {
                let xml = "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>";
                call(store, Request::put(format!("/{}?versioning", b.name)).body(xml.into()).map_err(bad)?).await?;
            }
        }
        for o in b.objects {
            // A delete marker still counts as existing: someone removed it on purpose.
            if store.find(&b.name, &o.key, None).is_ok() {
                continue;
            }
            let body = match (o.body, o.file) {
                (Some(text), None) => Body::from(text),
                (None, Some(f)) => {
                    let f = folder.join(f);
                    Body::from(tokio::fs::read(&f).await.map_err(|e| format!("{}: {e}", f.display()))?)
                }
                _ => return Err(format!("object {} needs either \"body\" or \"file\"", o.key)),
            };
            let mut req = Request::put(format!("/{}/{}", b.name, crate::util::url_encode(&o.key)));
            if let Some(t) = o.content_type {
                req = req.header("content-type", t);
            }
            for (k, v) in o.metadata {
                req = req.header(format!("x-amz-meta-{k}"), v);
            }
            call(store, req.body(body).map_err(|e| e.to_string())?).await?;
        }
    }
    let scope = Scope::new("", "us-east-1", "seed");
    for q in seed.sqs.queues {
        if sqs.queue(&format!("arn:aws:sqs:us-east-1:{}:{}", scope.account(), q.name)).is_err() {
            sqs.create(&serde_json::json!({"QueueName": q.name, "Attributes": q.attributes}), &scope).map_err(|e| format!("queue {}: {}", q.name, e.message))?;
        }
    }
    for t in &seed.dynamodb.tables {
        dynamo.seed(t, &scope).map_err(|e| format!("table {}: {}", t["TableName"], e.message))?;
    }
    // Anything that is already there is left as it is.
    let unless = |r: crate::error::Result<Value>, exists: &str, what: String| match r {
        Err(e) if e.code != exists => Err(format!("{what}: {}", e.message)),
        _ => Ok(()),
    };
    for s in &seed.secretsmanager {
        let known = secrets.call("DescribeSecret", &json!({"SecretId": s["Name"]}), &scope).is_ok();
        if !known {
            unless(secrets.call("CreateSecret", s, &scope), "ResourceExistsException", format!("secret {}", s["Name"]))?;
        }
    }
    for p in &seed.ssm {
        unless(ssm.call("PutParameter", p, &scope), "ParameterAlreadyExists", format!("parameter {}", p["Name"]))?;
    }
    for r in &seed.iam.roles {
        let mut r = r.clone();
        if r["AssumeRolePolicyDocument"].is_null() {
            r["AssumeRolePolicyDocument"] = json!(json!({"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Principal": {"AWS": "*"}, "Action": "sts:AssumeRole"}]}).to_string());
        }
        unless(iam.create("Role", &r, &scope), "EntityAlreadyExists", format!("role {}", r["RoleName"]))?;
    }
    Ok(())
}
