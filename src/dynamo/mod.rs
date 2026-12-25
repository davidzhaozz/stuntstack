//! DynamoDB and DynamoDB Streams.
mod expr;
mod value;

use crate::{
    Scope, awsjson,
    error::{AwsError, Result},
    kv::Kv,
    util::{iso, now_ms},
};
use axum::{body::Body, http::{Request, Response}};
use base64::{Engine, prelude::BASE64_STANDARD as B64};
use expr::{Cond, Names, Operand, Part, project};
use rusqlite::{Connection, OptionalExtension, Transaction, params, types::Value as Sql};
use serde_json::{Map, Value, json};
use std::{collections::{HashMap, HashSet}, path::Path, sync::{Arc, Mutex, MutexGuard}, time::Duration};
use value::{Item, clean_item, invalid, item_size, key_bytes, number, parts};

const TABLE: &str = "dynamo-table";
const MAX_ITEM: usize = 400 << 10;
const MAX_PAGE: usize = 1 << 20;
const MAX_BATCH: usize = 16 << 20;
const DAY: i64 = 86_400_000;

pub struct Dynamo {
    kv: Arc<Kv>,
    db: Mutex<Connection>,
    /// Recent transaction tokens: when, and a digest of the request.
    done: Mutex<HashMap<String, (i64, Vec<u8>)>>,
}

/// An error, with the extra fields some DynamoDB errors carry.
pub struct Fail(AwsError, Value);
impl<E: Into<AwsError>> From<E> for Fail {
    fn from(e: E) -> Fail {
        Fail(e.into(), json!({}))
    }
}
type Outcome<T> = std::result::Result<T, Fail>;

fn error(code: &'static str, m: impl Into<String>) -> AwsError {
    AwsError::new(400, code, m)
}
fn need<'a>(v: &'a Value, name: &str) -> Result<&'a str> {
    v[name].as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
        invalid(format!("1 validation error detected: Value null at '{}{}' failed to satisfy constraint: Member must not be null", name[..1].to_lowercase(), &name[1..]))
    })
}
fn seconds(ms: i64) -> Value {
    json!(ms as f64 / 1000.0)
}

#[derive(Clone)]
struct Key {
    name: String,
    kind: String,
}

struct Index {
    name: String,
    hash: Key,
    range: Option<Key>,
    projection: Value,
    global: bool,
}

/// The parts of a table's record that reading and writing need.
struct Table {
    name: String,
    arn: String,
    region: String,
    hash: Key,
    range: Option<Key>,
    indexes: Vec<Index>,
    stream: Option<(String, String)>,
}

fn keys(schema: &Value, definitions: &Value) -> Result<(Key, Option<Key>)> {
    let list = schema.as_array().cloned().unwrap_or_default();
    let all = |role: &str| list.iter().filter(|k| k["KeyType"] == role).collect::<Vec<_>>();
    let (hash, range) = (all("HASH"), all("RANGE"));
    if hash.len() > 1 || range.len() > 1 {
        return Err(AwsError::not_implemented("An index key made of several attributes"));
    }
    let key = |k: &Value| -> Result<Key> {
        let name = need(k, "AttributeName")?;
        let kind = definitions.as_array().into_iter().flatten().find(|d| d["AttributeName"] == name).and_then(|d| d["AttributeType"].as_str())
            .ok_or_else(|| invalid(format!("One or more parameter values were invalid: Some index key attributes are not defined in AttributeDefinitions. Keys: [{name}]")))?;
        if !matches!(kind, "S" | "N" | "B") {
            return Err(invalid(format!("Member must satisfy enum value set: [B, N, S] for attribute {name}")));
        }
        Ok(Key { name: name.into(), kind: kind.into() })
    };
    let first = hash.first().ok_or_else(|| invalid("Invalid KeySchema: Some index key attribute have no definition of type HASH"))?;
    Ok((key(first)?, range.first().map(|k| key(k)).transpose()?))
}

impl Table {
    fn of(r: &Value) -> Result<Table> {
        let d = &r["AttributeDefinitions"];
        let (hash, range) = keys(&r["KeySchema"], d)?;
        let mut indexes = vec![];
        for (list, global) in [("GlobalSecondaryIndexes", true), ("LocalSecondaryIndexes", false)] {
            for i in r[list].as_array().into_iter().flatten() {
                let (hash, range) = keys(&i["KeySchema"], d)?;
                indexes.push(Index { name: need(i, "IndexName")?.into(), hash, range, projection: i["Projection"].clone(), global });
            }
        }
        let arn = r["TableArn"].as_str().unwrap_or("").to_string();
        let stream = r["StreamSpecification"]["StreamEnabled"].as_bool().unwrap_or(false)
            .then(|| (r["LatestStreamArn"].as_str().unwrap_or("").into(), r["StreamSpecification"]["StreamViewType"].as_str().unwrap_or("").into()));
        Ok(Table { name: r["TableName"].as_str().unwrap_or("").into(), region: arn.split(':').nth(3).unwrap_or("").into(), arn, hash, range, indexes, stream })
    }

    fn key_names(&self) -> Vec<&str> {
        std::iter::once(&self.hash).chain(&self.range).map(|k| k.name.as_str()).collect()
    }

    /// The table's own key, taken from a whole item.
    fn key_of(&self, item: &Item) -> Item {
        self.key_names().iter().filter_map(|n| Some((n.to_string(), item.get(*n)?.clone()))).collect()
    }

    /// Sortable bytes for the key of an item that is about to be written.
    fn bytes(&self, item: &Item) -> Result<(Vec<u8>, Vec<u8>)> {
        let one = |k: &Key| -> Result<Vec<u8>> {
            let v = item.get(&k.name).ok_or_else(|| invalid(format!("One or more parameter values were invalid: Missing the key {} in the item", k.name)))?;
            let kind = parts(v).0;
            if kind != k.kind {
                return Err(invalid(format!("One or more parameter values were invalid: Type mismatch for key {} expected: {} actual: {kind}", k.name, k.kind)));
            }
            checked_key(k, v)
        };
        let (pk, sk) = (one(&self.hash)?, self.range.as_ref().map(one).transpose()?.unwrap_or_default());
        if pk.len() > 2048 || sk.len() > 1024 {
            return Err(invalid("One or more parameter values were invalid: Size of hashkey has exceeded the maximum size limit of 2048 bytes, or rangekey 1024 bytes"));
        }
        Ok((pk, sk))
    }

    /// Checks a key given on its own, which must have exactly the key attributes.
    fn lookup(&self, key: &Value) -> Result<(Item, Vec<u8>, Vec<u8>)> {
        let wrong = || invalid("The provided key element does not match the schema");
        let item = clean_item(key.as_object().ok_or_else(wrong)?, 0)?;
        let fits = |k: &Key| item.get(&k.name).is_some_and(|v| parts(v).0 == k.kind);
        if item.len() != self.key_names().len() || !fits(&self.hash) || !self.range.iter().all(fits) {
            return Err(wrong());
        }
        let (pk, sk) = self.bytes(&item)?;
        Ok((item, pk, sk))
    }
}

fn checked_key(k: &Key, v: &Value) -> Result<Vec<u8>> {
    let b = key_bytes(v).unwrap_or_default();
    if b.is_empty() {
        let what = if k.kind == "S" { "string" } else { "binary" };
        return Err(invalid(format!("One or more parameter values are not valid. The AttributeValue for a key attribute cannot contain an empty {what} value. Key: {}", k.name)));
    }
    Ok(b)
}

impl Index {
    /// The item's place in this index, or None if it lacks the index's keys.
    fn entry(&self, item: &Item) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        let one = |k: &Key| -> Result<Option<Vec<u8>>> {
            let Some(v) = item.get(&k.name) else { return Ok(None) };
            let kind = parts(v).0;
            if kind != k.kind {
                return Err(invalid(format!("One or more parameter values were invalid: Type mismatch for Index Key {} Expected: {} Actual: {kind} IndexName: {}", k.name, k.kind, self.name)));
            }
            checked_key(k, v).map(Some)
        };
        // Both are looked at, so a wrong type is reported even if the other key is missing.
        let (hash, range) = (one(&self.hash)?, self.range.as_ref().map(one).transpose()?);
        Ok(match (hash, range) {
            (Some(h), None) => Some((h, vec![])),
            (Some(h), Some(Some(r))) => Some((h, r)),
            _ => None,
        })
    }

    /// Attributes the index holds; None means all of them.
    fn projected(&self, t: &Table) -> Option<HashSet<String>> {
        if self.projection["ProjectionType"] == "ALL" {
            return None;
        }
        let mut names: HashSet<String> = t.key_names().into_iter().map(String::from).collect();
        names.extend(std::iter::once(&self.hash).chain(&self.range).map(|k| k.name.clone()));
        names.extend(self.projection["NonKeyAttributes"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)));
        Some(names)
    }
}

/// What a write did.
struct Change {
    key: Item,
    old: Option<Item>,
    new: Option<Item>,
    touched: Vec<expr::Path>,
}

/// One end of a range of sort keys.
enum Bound {
    None,
    Is(&'static str, Vec<u8>),
    Between(Vec<u8>, Vec<u8>),
    Prefix(Vec<u8>),
}

impl Dynamo {
    pub fn open(data_dir: &Path, kv: Arc<Kv>) -> Result<Arc<Dynamo>> {
        let db = Connection::open(data_dir.join("dynamo.db"))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
            CREATE TABLE IF NOT EXISTS items(tbl TEXT NOT NULL, pk BLOB NOT NULL, sk BLOB NOT NULL, item TEXT NOT NULL, size INTEGER NOT NULL, PRIMARY KEY(tbl, pk, sk)) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS entries(tbl TEXT NOT NULL, name TEXT NOT NULL, ipk BLOB NOT NULL, isk BLOB NOT NULL, pk BLOB NOT NULL, sk BLOB NOT NULL, PRIMARY KEY(tbl, name, ipk, isk, pk, sk)) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS records(seq INTEGER PRIMARY KEY AUTOINCREMENT, stream TEXT NOT NULL, at INTEGER NOT NULL, body TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS by_stream ON records(stream, seq);")?;
        Ok(Arc::new(Dynamo { kv, db: Mutex::new(db), done: Mutex::default() }))
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub async fn handle(&self, req: Request<Body>, scope: &Scope) -> Response<Body> {
        let result = match awsjson::read(req, 32 << 20).await {
            Ok((op, input)) => self.call(&op, &input, scope),
            Err(e) => Err(e.into()),
        };
        match result {
            Ok(v) => awsjson::reply(&v),
            Err(Fail(e, extra)) if extra.as_object().is_some_and(Map::is_empty) => e.json_response(),
            Err(Fail(e, mut extra)) => {
                extra["__type"] = json!(format!("com.amazonaws.dynamodb.v20120810#{}", e.code));
                extra["message"] = json!(e.message);
                extra["Message"] = json!(e.message);
                let mut r = awsjson::reply(&extra);
                *r.status_mut() = axum::http::StatusCode::BAD_REQUEST;
                r
            }
        }
    }

    /// Deletes expired items and old stream records.
    pub async fn watch(self: Arc<Self>) {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            for r in self.kv.list(TABLE).unwrap_or_default() {
                if let Some(name) = r["ttl"].as_str() {
                    let _ = self.expire(&r, name);
                }
            }
            let _ = self.db().execute("DELETE FROM records WHERE at<?", [now_ms() - DAY]);
        }
    }

    fn expire(&self, r: &Value, attribute: &str) -> Result<()> {
        let t = Table::of(r)?;
        let now = now_ms() / 1000;
        let mut db = self.db();
        let tx = db.transaction()?;
        let due: Vec<Item> = {
            let mut s = tx.prepare("SELECT item FROM items WHERE tbl=? AND instr(item, ?)>0")?;
            let rows = s.query_map(params![t.arn, json!(attribute).to_string()], |r| r.get::<_, String>(0))?;
            rows.filter_map(|i| serde_json::from_str::<Item>(&i.ok()?).ok()).filter(|i| {
                // Times more than five years old are taken to be mistakes, as on AWS.
                i.get(attribute).and_then(number).and_then(|n| n.to_string().split('.').next()?.parse::<i64>().ok()).is_some_and(|at| at < now && at > now - 5 * 365 * 86_400)
            }).collect()
        };
        for item in &due {
            let (pk, sk) = t.bytes(item)?;
            self.store(&tx, &t, (&pk, &sk), Some(item), None, true)?;
        }
        tx.commit()?;
        Ok(())
    }

    // ---- tables ----

    fn record(&self, name: &str, scope: &Scope) -> Result<Option<Value>> {
        // A table may also be named by its ARN.
        self.kv.get(TABLE, &format!("arn:aws:dynamodb:{}:{}:table/{}", scope.region, scope.account(), name.rsplit('/').next().unwrap_or(name)))
    }

    fn table(&self, input: &Value, scope: &Scope) -> Result<Table> {
        Table::of(&self.record(need(input, "TableName")?, scope)?.ok_or_else(|| error("ResourceNotFoundException", "Requested resource not found"))?)
    }

    fn table_record(&self, input: &Value, scope: &Scope) -> Result<Value> {
        let name = need(input, "TableName")?;
        self.record(name, scope)?.ok_or_else(|| error("ResourceNotFoundException", format!("Requested resource not found: Table: {name} not found")))
    }

    fn save(&self, r: &Value) -> Result<()> {
        self.kv.put(TABLE, r["TableArn"].as_str().unwrap(), r)
    }

    pub fn create(&self, input: &Value, scope: &Scope) -> Result<Value> {
        let name = need(input, "TableName")?;
        if !(3..=255).contains(&name.len()) || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)) {
            return Err(invalid("TableName must be at least 3 characters long and at most 255 characters long, and can only contain letters, numbers, '_', '-' and '.'"));
        }
        for k in ["VectorIndexes", "GlobalTableSourceArn"] {
            if !input[k].is_null() {
                return Err(AwsError::not_implemented(format!("The DynamoDB table setting {k}")));
            }
        }
        if self.record(name, scope)?.is_some() {
            return Err(error("ResourceInUseException", format!("Table already exists: {name}")));
        }
        let on_demand = input["BillingMode"] == "PAY_PER_REQUEST";
        if !on_demand && input["ProvisionedThroughput"].is_null() {
            return Err(invalid("One or more parameter values were invalid: ReadCapacityUnits and WriteCapacityUnits must both be specified when BillingMode is PROVISIONED"));
        }
        let now = now_ms();
        let mut r = json!({
            "TableName": name, "TableArn": format!("arn:aws:dynamodb:{}:{}:table/{name}", scope.region, scope.account()), "TableId": uuid::Uuid::new_v4().to_string(),
            "AttributeDefinitions": input["AttributeDefinitions"], "KeySchema": input["KeySchema"], "created": now,
            "BillingMode": if on_demand { "PAY_PER_REQUEST" } else { "PROVISIONED" }, "ProvisionedThroughput": input["ProvisionedThroughput"],
            "DeletionProtectionEnabled": input["DeletionProtectionEnabled"].as_bool().unwrap_or(false), "TableClass": input["TableClass"], "SSE": input["SSESpecification"], "Tags": input["Tags"].as_array().cloned().unwrap_or_default()
        });
        for k in ["GlobalSecondaryIndexes", "LocalSecondaryIndexes"] {
            if input[k].as_array().is_some_and(|a| !a.is_empty()) {
                r[k] = input[k].clone();
            }
        }
        set_stream(&mut r, &input["StreamSpecification"]);
        let t = Table::of(&r)?;
        check_definitions(&t, &r)?;
        // Left over only if a delete was cut short.
        self.wipe(&t.arn)?;
        self.save(&r)?;
        self.describe(&r)
    }

    fn wipe(&self, arn: &str) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM items WHERE tbl=?", [arn])?;
        tx.execute("DELETE FROM entries WHERE tbl=?", [arn])?;
        tx.commit()?;
        Ok(())
    }

    fn describe(&self, r: &Value) -> Result<Value> {
        let arn = r["TableArn"].as_str().unwrap();
        let db = self.db();
        let (count, bytes): (i64, i64) = db.query_row("SELECT COUNT(*), COALESCE(SUM(size),0) FROM items WHERE tbl=?", [arn], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let throughput = |v: &Value| json!({"NumberOfDecreasesToday": 0, "ReadCapacityUnits": v["ReadCapacityUnits"].as_i64().unwrap_or(0), "WriteCapacityUnits": v["WriteCapacityUnits"].as_i64().unwrap_or(0)});
        let mut out = json!({
            "AttributeDefinitions": r["AttributeDefinitions"], "TableName": r["TableName"], "KeySchema": r["KeySchema"], "TableStatus": "ACTIVE", "CreationDateTime": seconds(r["created"].as_i64().unwrap_or(0)),
            "ProvisionedThroughput": throughput(&r["ProvisionedThroughput"]), "TableSizeBytes": bytes, "ItemCount": count, "TableArn": arn, "TableId": r["TableId"], "DeletionProtectionEnabled": r["DeletionProtectionEnabled"]
        });
        if r["BillingMode"] == "PAY_PER_REQUEST" {
            out["BillingModeSummary"] = json!({"BillingMode": "PAY_PER_REQUEST", "LastUpdateToPayPerRequestDateTime": seconds(r["created"].as_i64().unwrap_or(0))});
        }
        if r["TableClass"].is_string() {
            out["TableClassSummary"] = json!({"TableClass": r["TableClass"]});
        }
        if r["SSE"]["Enabled"] == true {
            out["SSEDescription"] = json!({"Status": "ENABLED", "SSEType": "KMS", "KMSMasterKeyArn": r["SSE"]["KMSMasterKeyId"].as_str().unwrap_or("alias/aws/dynamodb")});
        }
        for (k, global) in [("GlobalSecondaryIndexes", true), ("LocalSecondaryIndexes", false)] {
            let Some(list) = r[k].as_array().filter(|l| !l.is_empty()) else { continue };
            let mut all = vec![];
            for i in list {
                let name = i["IndexName"].as_str().unwrap_or("");
                let n: i64 = db.query_row("SELECT COUNT(*) FROM entries WHERE tbl=? AND name=?", [arn, name], |r| r.get(0))?;
                let mut x = json!({"IndexName": name, "KeySchema": i["KeySchema"], "Projection": i["Projection"], "IndexSizeBytes": 0, "ItemCount": n, "IndexArn": format!("{arn}/index/{name}")});
                if global {
                    x["IndexStatus"] = json!("ACTIVE");
                    x["ProvisionedThroughput"] = throughput(&i["ProvisionedThroughput"]);
                }
                all.push(x);
            }
            out[k] = json!(all);
        }
        for k in ["StreamSpecification", "LatestStreamArn", "LatestStreamLabel"] {
            if !r[k].is_null() {
                out[k] = r[k].clone();
            }
        }
        Ok(out)
    }

    fn update_table(&self, input: &Value, scope: &Scope) -> Result<Value> {
        let mut r = self.table_record(input, scope)?;
        for k in ["ReplicaUpdates", "VectorIndexUpdates", "GlobalTableWitnessUpdates"] {
            if !input[k].is_null() {
                return Err(AwsError::not_implemented(format!("The DynamoDB table setting {k}")));
            }
        }
        for k in ["BillingMode", "ProvisionedThroughput", "DeletionProtectionEnabled", "TableClass"] {
            if !input[k].is_null() {
                r[k] = input[k].clone();
            }
        }
        if !input["SSESpecification"].is_null() {
            r["SSE"] = input["SSESpecification"].clone();
        }
        let spec = &input["StreamSpecification"];
        if !spec.is_null() {
            if spec["StreamEnabled"] == r["StreamSpecification"]["StreamEnabled"] {
                return Err(invalid(if spec["StreamEnabled"] == true { "Table already has an enabled stream" } else { "Table has no stream to disable" }));
            }
            set_stream(&mut r, spec);
        }
        for d in input["AttributeDefinitions"].as_array().into_iter().flatten() {
            let all = r["AttributeDefinitions"].as_array_mut().unwrap();
            if !all.iter().any(|x| x["AttributeName"] == d["AttributeName"]) {
                all.push(d.clone());
            }
        }
        let arn = r["TableArn"].as_str().unwrap().to_string();
        let mut built: Vec<String> = vec![];
        for u in input["GlobalSecondaryIndexUpdates"].as_array().into_iter().flatten() {
            let mut all = r["GlobalSecondaryIndexes"].as_array().cloned().unwrap_or_default();
            if !u["Create"].is_null() {
                let name = need(&u["Create"], "IndexName")?;
                if all.iter().any(|i| i["IndexName"] == name) {
                    return Err(invalid(format!("Attempting to create an index which already exists: {name}")));
                }
                all.push(u["Create"].clone());
                built.push(name.into());
            }
            for k in ["Delete", "Update"].into_iter().filter(|k| !u[*k].is_null()) {
                let name = need(&u[k], "IndexName")?;
                let at = all.iter().position(|i| i["IndexName"] == name).ok_or_else(|| error("ResourceNotFoundException", format!("Requested resource not found: Index: {name} not found")))?;
                if k == "Update" {
                    all[at]["ProvisionedThroughput"] = u[k]["ProvisionedThroughput"].clone();
                    continue;
                }
                all.remove(at);
                self.db().execute("DELETE FROM entries WHERE tbl=? AND name=?", [arn.as_str(), name])?;
            }
            r["GlobalSecondaryIndexes"] = json!(all);
        }
        // Definitions only used by a deleted index go too.
        let t = Table::of(&r)?;
        let used = key_attributes(&t);
        r["AttributeDefinitions"].as_array_mut().unwrap().retain(|d| used.contains(d["AttributeName"].as_str().unwrap_or("")));
        check_definitions(&t, &r)?;
        if !built.is_empty() {
            let mut db = self.db();
            let tx = db.transaction()?;
            {
                let mut s = tx.prepare("SELECT pk,sk,item FROM items WHERE tbl=?")?;
                let mut rows = s.query([&arn])?;
                while let Some(row) = rows.next()? {
                    let (pk, sk, item): (Vec<u8>, Vec<u8>, Item) = (row.get(0)?, row.get(1)?, serde_json::from_str(&row.get::<_, String>(2)?).unwrap_or_default());
                    for i in t.indexes.iter().filter(|i| built.contains(&i.name)) {
                        // Existing items with the wrong type are left out of a new index.
                        if let Ok(Some((ipk, isk))) = i.entry(&item) {
                            tx.execute("INSERT OR REPLACE INTO entries VALUES(?,?,?,?,?,?)", params![arn, i.name, ipk, isk, pk, sk])?;
                        }
                    }
                }
            }
            tx.commit()?;
        }
        self.save(&r)?;
        self.describe(&r)
    }

    fn call(&self, op: &str, input: &Value, scope: &Scope) -> Outcome<Value> {
        for k in ["Expected", "AttributeUpdates", "KeyConditions", "QueryFilter", "ScanFilter", "ConditionalOperator"] {
            if !input[k].is_null() {
                return Err(AwsError::not_implemented(format!("The old DynamoDB parameter {k} (use expressions instead)")).into());
            }
        }
        match op {
            "CreateTable" => {
                let mut d = self.create(input, scope)?;
                d["TableStatus"] = json!("CREATING");
                Ok(json!({"TableDescription": d}))
            }
            "DescribeTable" => Ok(json!({"Table": self.describe(&self.table_record(input, scope)?)?})),
            "UpdateTable" => Ok(json!({"TableDescription": self.update_table(input, scope)?})),
            "DeleteTable" => {
                let r = self.table_record(input, scope)?;
                if r["DeletionProtectionEnabled"] == true {
                    return Err(invalid("Resource cannot be deleted as it is currently protected against deletion. Disable deletion protection first.").into());
                }
                let mut d = self.describe(&r)?;
                self.kv.delete(TABLE, r["TableArn"].as_str().unwrap())?;
                self.wipe(r["TableArn"].as_str().unwrap())?;
                d["TableStatus"] = json!("DELETING");
                Ok(json!({"TableDescription": d}))
            }
            "ListTables" => {
                let prefix = format!("arn:aws:dynamodb:{}:{}:", scope.region, scope.account());
                let mut names: Vec<String> = self.kv.list(TABLE)?.iter().filter(|r| r["TableArn"].as_str().unwrap_or("").starts_with(&prefix)).filter_map(|r| r["TableName"].as_str().map(String::from)).collect();
                names.sort();
                let after = input["ExclusiveStartTableName"].as_str().unwrap_or("");
                let limit = input["Limit"].as_u64().unwrap_or(100).clamp(1, 100) as usize;
                let mut names: Vec<_> = names.into_iter().filter(|n| n.as_str() > after).collect();
                let more = names.len() > limit;
                names.truncate(limit);
                let mut out = json!({"TableNames": names});
                if more {
                    out["LastEvaluatedTableName"] = out["TableNames"][limit - 1].clone();
                }
                Ok(out)
            }
            "UpdateTimeToLive" => {
                let mut r = self.table_record(input, scope)?;
                let s = &input["TimeToLiveSpecification"];
                let on = s["Enabled"] == true;
                if on == r["ttl"].is_string() {
                    return Err(invalid(if on { "TimeToLive is already enabled" } else { "TimeToLive is already disabled" }).into());
                }
                r["ttl"] = if on { json!(need(s, "AttributeName")?) } else { Value::Null };
                self.save(&r)?;
                Ok(json!({"TimeToLiveSpecification": s}))
            }
            "DescribeTimeToLive" => {
                let r = self.table_record(input, scope)?;
                Ok(json!({"TimeToLiveDescription": if r["ttl"].is_string() { json!({"TimeToLiveStatus": "ENABLED", "AttributeName": r["ttl"]}) } else { json!({"TimeToLiveStatus": "DISABLED"}) }}))
            }
            // Backups are not kept, but infrastructure tools ask about them for every table.
            "DescribeContinuousBackups" => {
                self.table_record(input, scope)?;
                Ok(json!({"ContinuousBackupsDescription": {"ContinuousBackupsStatus": "DISABLED", "PointInTimeRecoveryDescription": {"PointInTimeRecoveryStatus": "DISABLED"}}}))
            }
            "DescribeLimits" => Ok(json!({"AccountMaxReadCapacityUnits": 80000, "AccountMaxWriteCapacityUnits": 80000, "TableMaxReadCapacityUnits": 40000, "TableMaxWriteCapacityUnits": 40000})),
            "TagResource" | "UntagResource" | "ListTagsOfResource" => {
                let mut r = self.record(need(input, "ResourceArn")?, scope)?.ok_or_else(|| error("ResourceNotFoundException", "Requested resource not found"))?;
                if op == "ListTagsOfResource" {
                    return Ok(json!({"Tags": r["Tags"]}));
                }
                let new = input["Tags"].as_array().cloned().unwrap_or_default();
                let tags = r["Tags"].as_array_mut().unwrap();
                tags.retain(|t| !new.iter().any(|n| n["Key"] == t["Key"]) && !input["TagKeys"].as_array().is_some_and(|k| k.contains(&t["Key"])));
                tags.extend(new);
                self.save(&r)?;
                Ok(json!({}))
            }
            "PutItem" | "UpdateItem" | "DeleteItem" => self.write_one(op, input, scope),
            "GetItem" => {
                let t = self.table(input, scope)?;
                let item = self.read(&t, input, &input["Key"])?;
                let mut out = json!({});
                capacity(&mut out, input, &t, item.as_ref().map_or(0, |i| i.1), if input["ConsistentRead"] == true { 1.0 } else { 0.5 }, 4096);
                if let Some((i, _)) = item {
                    out["Item"] = json!(i);
                }
                Ok(out)
            }
            "Query" | "Scan" => self.search(op == "Query", input, scope),
            "BatchGetItem" => self.batch_get(input, scope),
            "BatchWriteItem" => self.batch_write(input, scope),
            "TransactWriteItems" => self.transact(input, scope),
            "TransactGetItems" => {
                let all = input["TransactItems"].as_array().filter(|a| (1..=100).contains(&a.len())).ok_or_else(|| invalid("Member must have length less than or equal to 100 and at least 1"))?;
                let mut out = vec![];
                for x in all {
                    let g = &x["Get"];
                    out.push(self.read(&self.table(g, scope)?, g, &g["Key"])?.map_or(json!({}), |(i, _)| json!({"Item": i})));
                }
                Ok(json!({"Responses": out}))
            }
            "ListStreams" | "DescribeStream" | "GetShardIterator" | "GetRecords" => Ok(self.streams(op, input, scope)?),
            _ => Err(AwsError::not_implemented(format!("dynamodb:{op}")).into()),
        }
    }

    // ---- items ----

    fn load(db: &Connection, t: &Table, pk: &[u8], sk: &[u8]) -> Result<Option<Item>> {
        let text: Option<String> = db.query_row("SELECT item FROM items WHERE tbl=? AND pk=? AND sk=?", params![t.arn, pk, sk], |r| r.get(0)).optional()?;
        Ok(text.and_then(|t| serde_json::from_str(&t).ok()))
    }

    /// Reads one item, with its size before any projection.
    fn read(&self, t: &Table, input: &Value, key: &Value) -> Result<Option<(Item, usize)>> {
        let names = Names::of(input)?;
        let paths = names.projection(input)?;
        names.all_used()?;
        let (_, pk, sk) = t.lookup(key)?;
        Ok(Self::load(&self.db(), t, &pk, &sk)?.map(|i| {
            let size = item_size(&i);
            (paths.map_or(i.clone(), |p| project(&i, &p)), size)
        }))
    }

    /// Writes an item and everything that follows from it: indexes and the stream.
    fn store(&self, tx: &Transaction, t: &Table, (pk, sk): (&[u8], &[u8]), old: Option<&Item>, new: Option<&Item>, expired: bool) -> Result<()> {
        if old == new {
            return Ok(());
        }
        match new {
            Some(i) => {
                let size = item_size(i);
                if size > MAX_ITEM {
                    return Err(invalid("Item size has exceeded the maximum allowed size"));
                }
                tx.execute("INSERT OR REPLACE INTO items VALUES(?,?,?,?,?)", params![t.arn, pk, sk, Value::Object(i.clone()).to_string(), size as i64])?
            }
            None => tx.execute("DELETE FROM items WHERE tbl=? AND pk=? AND sk=?", params![t.arn, pk, sk])?,
        };
        for x in &t.indexes {
            let before = old.and_then(|i| x.entry(i).ok()).flatten();
            let after = new.map(|i| x.entry(i)).transpose()?.flatten();
            if before == after {
                continue;
            }
            if let Some((ipk, isk)) = before {
                tx.execute("DELETE FROM entries WHERE tbl=? AND name=? AND ipk=? AND isk=? AND pk=? AND sk=?", params![t.arn, x.name, ipk, isk, pk, sk])?;
            }
            if let Some((ipk, isk)) = after {
                tx.execute("INSERT OR REPLACE INTO entries VALUES(?,?,?,?,?,?)", params![t.arn, x.name, ipk, isk, pk, sk])?;
            }
        }
        if let Some((stream, view)) = &t.stream {
            let mut d = json!({"ApproximateCreationDateTime": now_ms() / 1000, "Keys": t.key_of(new.or(old).unwrap()), "StreamViewType": view});
            for (field, image) in [("NewImage", new), ("OldImage", old)] {
                if let Some(i) = image && (view.starts_with(&field[..3].to_uppercase()) || view == "NEW_AND_OLD_IMAGES") {
                    d[field] = json!(i);
                }
            }
            d["SizeBytes"] = json!(old.map_or(0, item_size) + new.map_or(0, item_size));
            let mut body = json!({
                "eventID": uuid::Uuid::new_v4().simple().to_string(), "eventName": match (old, new) { (None, _) => "INSERT", (_, None) => "REMOVE", _ => "MODIFY" },
                "eventVersion": "1.1", "eventSource": "aws:dynamodb", "awsRegion": t.region, "dynamodb": d
            });
            if expired {
                body["userIdentity"] = json!({"PrincipalId": "dynamodb.amazonaws.com", "Type": "Service"});
            }
            tx.execute("INSERT INTO records(stream,at,body) VALUES(?,?,?)", params![stream, now_ms(), body.to_string()])?;
        }
        Ok(())
    }

    /// Runs one Put, Update, Delete or ConditionCheck inside a transaction.
    fn change(&self, tx: &Transaction, t: &Table, kind: &str, input: &Value) -> Outcome<Change> {
        let names = Names::of(input)?;
        let update = if kind == "Update" { names.update(input)? } else { None };
        let condition = names.condition("ConditionExpression", input)?;
        names.all_used()?;
        let (key, put, pk, sk) = if kind == "Put" {
            let item = clean_item(input["Item"].as_object().ok_or_else(|| invalid("Item must be given"))?, 0)?;
            let (pk, sk) = t.bytes(&item)?;
            (t.key_of(&item), Some(item), pk, sk)
        } else {
            let (key, pk, sk) = t.lookup(&input["Key"])?;
            (key, None, pk, sk)
        };
        let old = Self::load(tx, t, &pk, &sk)?;
        let nothing = Item::new();
        if condition.is_some_and(|c| !c.holds(old.as_ref().unwrap_or(&nothing))) {
            let mut extra = json!({});
            if let (Some(i), "ALL_OLD") = (&old, input["ReturnValuesOnConditionCheckFailure"].as_str().unwrap_or("")) {
                extra["Item"] = json!(i);
            }
            return Err(Fail(error("ConditionalCheckFailedException", "The conditional request failed"), extra));
        }
        let touched: Vec<_> = update.iter().flat_map(|u| u.paths().cloned()).collect();
        let new = match kind {
            "Put" => put,
            "Delete" => None,
            "Update" => {
                if let Some(Part::Name(n)) = touched.iter().map(|p| &p[0]).find(|p| matches!(p, Part::Name(n) if key.contains_key(n))) {
                    return Err(invalid(format!("One or more parameter values were invalid: Cannot update attribute {n}. This attribute is part of the key")).into());
                }
                // Updating an item that does not exist creates it.
                let from = old.as_ref().unwrap_or(&key);
                Some(update.map_or(Ok(from.clone()), |u| u.apply(from))?)
            }
            _ => return Ok(Change { key, new: old.clone(), old, touched }),
        };
        self.store(tx, t, (&pk, &sk), old.as_ref(), new.as_ref(), false)?;
        Ok(Change { key, old, new, touched })
    }

    fn write_one(&self, op: &str, input: &Value, scope: &Scope) -> Outcome<Value> {
        let t = self.table(input, scope)?;
        let wanted = input["ReturnValues"].as_str().unwrap_or("NONE");
        let allowed: &[&str] = if op == "UpdateItem" { &["NONE", "ALL_OLD", "UPDATED_OLD", "ALL_NEW", "UPDATED_NEW"] } else { &["NONE", "ALL_OLD"] };
        if !allowed.contains(&wanted) {
            return Err(invalid("Return values set to invalid value").into());
        }
        let c = {
            let mut db = self.db();
            let tx = db.transaction().map_err(AwsError::from)?;
            let c = self.change(&tx, &t, op.trim_end_matches("Item"), input)?;
            tx.commit().map_err(AwsError::from)?;
            c
        };
        let image = match wanted {
            "ALL_OLD" => c.old.clone(),
            "ALL_NEW" => c.new.clone(),
            "UPDATED_OLD" => c.old.as_ref().map(|i| project(i, &c.touched)),
            "UPDATED_NEW" => c.new.as_ref().map(|i| project(i, &c.touched)),
            _ => None,
        };
        let mut out = json!({});
        if let Some(i) = image.filter(|i| !i.is_empty()) {
            out["Attributes"] = json!(i);
        }
        capacity(&mut out, input, &t, c.old.as_ref().map_or(0, item_size).max(c.new.as_ref().map_or(0, item_size)), 1.0, 1024);
        Ok(out)
    }

    fn batch_write(&self, input: &Value, scope: &Scope) -> Outcome<Value> {
        let all = input["RequestItems"].as_object().filter(|o| !o.is_empty()).ok_or_else(|| invalid("The batch write request list for a table cannot be null or empty"))?;
        let count: usize = all.values().map(|v| v.as_array().map_or(0, Vec::len)).sum();
        if !(1..=25).contains(&count) {
            return Err(invalid("Too many items requested for the BatchWriteItem call, or none at all; the limit is 25").into());
        }
        let mut used = vec![];
        let mut db = self.db();
        let tx = db.transaction().map_err(AwsError::from)?;
        for (name, requests) in all {
            let t = self.table(&json!({"TableName": name}), scope)?;
            let (mut seen, mut units) = (HashSet::new(), 0.0);
            for r in requests.as_array().into_iter().flatten() {
                let (kind, body) = if r["PutRequest"].is_null() { ("Delete", &r["DeleteRequest"]) } else { ("Put", &r["PutRequest"]) };
                let c = self.change(&tx, &t, kind, body)?;
                if !seen.insert(t.bytes(&c.key)?) {
                    return Err(invalid("Provided list of item keys contains duplicates").into());
                }
                units += c.old.as_ref().map_or(0, item_size).max(c.new.as_ref().map_or(0, item_size)).div_ceil(1024).max(1) as f64;
            }
            used.push(json!({"TableName": name, "CapacityUnits": units}));
        }
        tx.commit().map_err(AwsError::from)?;
        let mut out = json!({"UnprocessedItems": {}});
        if matches!(input["ReturnConsumedCapacity"].as_str(), Some("TOTAL" | "INDEXES")) {
            out["ConsumedCapacity"] = json!(used);
        }
        Ok(out)
    }

    fn batch_get(&self, input: &Value, scope: &Scope) -> Outcome<Value> {
        let all = input["RequestItems"].as_object().filter(|o| !o.is_empty()).ok_or_else(|| invalid("The batch get request list for a table cannot be null or empty"))?;
        if all.values().map(|v| v["Keys"].as_array().map_or(0, Vec::len)).sum::<usize>() > 100 {
            return Err(invalid("Too many items requested for the BatchGetItem call").into());
        }
        let (mut found, mut left, mut total) = (json!({}), json!({}), 0);
        for (name, r) in all {
            let t = self.table(&json!({"TableName": name}), scope)?;
            let (mut seen, mut items, mut skipped) = (HashSet::new(), vec![], vec![]);
            for k in r["Keys"].as_array().into_iter().flatten() {
                let (_, pk, sk) = t.lookup(k)?;
                if !seen.insert((pk, sk)) {
                    return Err(invalid("Provided list of item keys contains duplicates").into());
                }
                // Past the size limit, the rest is handed back to be asked for again.
                if total > MAX_BATCH {
                    skipped.push(k.clone());
                } else if let Some((i, size)) = self.read(&t, r, k)? {
                    total += size;
                    items.push(i);
                }
            }
            found[name] = json!(items);
            if !skipped.is_empty() {
                left[name] = r.clone();
                left[name]["Keys"] = json!(skipped);
            }
        }
        Ok(json!({"Responses": found, "UnprocessedKeys": left}))
    }

    fn transact(&self, input: &Value, scope: &Scope) -> Outcome<Value> {
        use sha2::Digest;
        let all = input["TransactItems"].as_array().filter(|a| (1..=100).contains(&a.len())).ok_or_else(|| invalid("Member must have length less than or equal to 100 and at least 1"))?;
        let digest = sha2::Sha256::digest(input["TransactItems"].to_string()).to_vec();
        let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        done.retain(|_, (at, _)| now_ms() - *at < 600_000);
        let token = input["ClientRequestToken"].as_str().map(|t| format!("{} {} {t}", scope.account(), scope.region));
        if let Some((_, was)) = token.as_ref().and_then(|t| done.get(t)) {
            if *was != digest {
                return Err(error("IdempotentParameterMismatchException", "Provided idempotent token was already used with different parameters").into());
            }
            return Ok(json!({}));
        }
        let mut db = self.db();
        let tx = db.transaction().map_err(AwsError::from)?;
        let (mut reasons, mut seen, mut failed) = (vec![], HashSet::new(), false);
        for x in all {
            let (kind, body) = ["Put", "Update", "Delete", "ConditionCheck"].into_iter().map(|k| (k, &x[k])).find(|(_, b)| !b.is_null())
                .ok_or_else(|| invalid("TransactItems can only contain one of Check, Put, Update or Delete"))?;
            let t = self.table(body, scope)?;
            let key = if kind == "Put" { t.bytes(&clean_item(body["Item"].as_object().unwrap_or(&Item::new()), 0)?)? } else { t.lookup(&body["Key"]).map(|k| (k.1, k.2))? };
            if !seen.insert((t.arn.clone(), key)) {
                return Err(invalid("Transaction request cannot include multiple operations on one item").into());
            }
            match self.change(&tx, &t, kind, body) {
                Ok(_) => reasons.push(json!({"Code": "None"})),
                Err(Fail(e, extra)) => {
                    // Mistakes in the request itself are reported as such.
                    let code = match e.code {
                        "ConditionalCheckFailedException" => "ConditionalCheckFailed",
                        "ValidationException" if !e.message.contains("xpression:") && !e.message.contains("ExpressionAttribute") => "ValidationError",
                        _ => return Err(Fail(e, extra)),
                    };
                    failed = true;
                    let mut r = json!({"Code": code, "Message": e.message});
                    if !extra["Item"].is_null() {
                        r["Item"] = extra["Item"].clone();
                    }
                    reasons.push(r);
                }
            }
        }
        if failed {
            let codes: Vec<_> = reasons.iter().filter_map(|r| r["Code"].as_str()).collect();
            let m = format!("Transaction cancelled, please refer cancellation reasons for specific reasons [{}]", codes.join(", "));
            return Err(Fail(error("TransactionCanceledException", m), json!({"CancellationReasons": reasons})));
        }
        tx.commit().map_err(AwsError::from)?;
        if let Some(t) = token {
            done.insert(t, (now_ms(), digest));
        }
        Ok(json!({}))
    }

    // ---- query and scan ----

    fn search(&self, query: bool, input: &Value, scope: &Scope) -> Outcome<Value> {
        let t = self.table(input, scope)?;
        let index = match input["IndexName"].as_str() {
            None => None,
            Some(n) => Some(t.indexes.iter().find(|i| i.name == n).ok_or_else(|| invalid(format!("The table does not have the specified index: {n}")))?),
        };
        if index.is_some_and(|i| i.global) && input["ConsistentRead"] == true {
            return Err(invalid("Consistent reads are not supported on global secondary indexes").into());
        }
        let names = Names::of(input)?;
        let (hash, range) = index.map_or((&t.hash, t.range.as_ref()), |i| (&i.hash, i.range.as_ref()));
        let mut part = None;
        let mut bound = Bound::None;
        if query {
            let c = names.condition("KeyConditionExpression", input)?.ok_or_else(|| invalid("Either the KeyConditions or KeyConditionExpression parameter must be specified in the request."))?;
            (part, bound) = key_condition(c, hash, range)?;
        }
        let filter = names.condition("FilterExpression", input)?;
        let paths = names.projection(input)?;
        names.all_used()?;
        if let (true, Some(f)) = (query, &filter) {
            let own: Vec<_> = std::iter::once(hash).chain(range).collect();
            if let Some(k) = own.iter().find(|k| mentions(f, &k.name)) {
                return Err(invalid(format!("Filter Expression can only contain non-primary key attributes: Primary key attribute: {}", k.name)).into());
            }
        }
        let select = input["Select"].as_str().unwrap_or("");
        let held = index.and_then(|i| i.projected(&t));
        let global = index.is_some_and(|i| i.global);
        if let (true, Some(h)) = (global, &held) {
            let absent = paths.iter().flatten().find_map(|p| match &p[0] { Part::Name(n) if !h.contains(n) => Some(n), _ => None });
            if select == "ALL_ATTRIBUTES" || absent.is_some() {
                return Err(invalid(format!("One or more parameter values were invalid: Global secondary index {} does not project {}", index.unwrap().name, absent.map_or("all attributes".into(), |n| format!("[{n}]")))).into());
            }
        }
        // Local indexes fetch what they lack from the table.
        let held = held.filter(|_| global || (paths.is_none() && select != "ALL_ATTRIBUTES"));
        let limit = match input["Limit"].as_i64() {
            Some(n) if n < 1 => return Err(invalid("Limit must be greater than or equal to 1").into()),
            n => n.map_or(usize::MAX, |n| n as usize),
        };
        let forward = input["ScanIndexForward"].as_bool().unwrap_or(true);
        let segment = match (input["Segment"].as_u64(), input["TotalSegments"].as_u64()) {
            (None, None) => None,
            (Some(s), Some(n)) if s < n && n <= 1_000_000 => Some((s, n)),
            _ => return Err(invalid("The Segment parameter is zero-based and must be less than parameter TotalSegments, and both must be given").into()),
        };

        // Rows are ordered by partition, sort key, then the table's own key.
        let mut args: Vec<Sql> = vec![Sql::Text(t.arn.clone())];
        let mut sql = match index {
            None => "SELECT i.pk, i.sk, i.pk, i.sk, i.item FROM items i WHERE i.tbl=?".to_string(),
            Some(i) => {
                args.push(Sql::Text(i.name.clone()));
                "SELECT e.ipk, e.isk, e.pk, e.sk, i.item FROM entries e JOIN items i ON i.tbl=e.tbl AND i.pk=e.pk AND i.sk=e.sk WHERE e.tbl=? AND e.name=?".into()
            }
        };
        let (p, s, order) = if index.is_some() { ("e.ipk", "e.isk", vec!["e.ipk", "e.isk", "e.pk", "e.sk"]) } else { ("i.pk", "i.sk", vec!["i.pk", "i.sk"]) };
        if let Some(v) = &part {
            sql += &format!(" AND {p}=?");
            args.push(Sql::Blob(v.clone()));
        }
        match bound {
            Bound::None => {}
            Bound::Is(op, v) => {
                sql += &format!(" AND {s}{op}?");
                args.push(Sql::Blob(v));
            }
            Bound::Between(a, b) => {
                sql += &format!(" AND {s}>=? AND {s}<=?");
                args.extend([Sql::Blob(a), Sql::Blob(b)]);
            }
            Bound::Prefix(v) => {
                sql += &format!(" AND {s}>=? AND substr({s},1,{})=?", v.len());
                args.extend([Sql::Blob(v.clone()), Sql::Blob(v)]);
            }
        }
        if let Some(start) = input["ExclusiveStartKey"].as_object() {
            let wrong = || invalid("The provided starting key is invalid");
            let start = clean_item(start, 0)?;
            let (pk, sk) = t.bytes(&start).map_err(|_| wrong())?;
            let mut at = match index {
                None => vec![],
                Some(i) => {
                    let (a, b) = i.entry(&start).ok().flatten().ok_or_else(wrong)?;
                    vec![a, b]
                }
            };
            at.extend([pk, sk]);
            if part.as_ref().is_some_and(|p| *p != at[0]) {
                return Err(invalid("The provided starting key is outside query boundaries based on provided conditions").into());
            }
            sql += &format!(" AND ({}){}({})", order.join(","), if forward { ">" } else { "<" }, vec!["?"; order.len()].join(","));
            args.extend(at.into_iter().map(Sql::Blob));
        }
        let direction = if forward { "" } else { " DESC" };
        sql += &format!(" ORDER BY {}", order.iter().map(|c| format!("{c}{direction}")).collect::<Vec<_>>().join(","));

        let (mut items, mut count, mut scanned, mut bytes, mut last) = (vec![], 0, 0, 0, None);
        let db = self.db();
        let mut st = db.prepare_cached(&sql).map_err(AwsError::from)?;
        let mut rows = st.query(rusqlite::params_from_iter(args)).map_err(AwsError::from)?;
        while let Some(r) = rows.next().map_err(AwsError::from)? {
            if let Some((s, n)) = segment && spread(&r.get::<_, Vec<u8>>(0).map_err(AwsError::from)?) % n != s {
                continue;
            }
            let whole: Item = serde_json::from_str(&r.get::<_, String>(4).map_err(AwsError::from)?).unwrap_or_default();
            let item: Item = match &held {
                Some(h) => whole.iter().filter(|(k, _)| h.contains(*k)).map(|(k, v)| (k.clone(), v.clone())).collect(),
                None => whole.clone(),
            };
            scanned += 1;
            bytes += item_size(&item);
            if filter.as_ref().is_none_or(|f| f.holds(&item)) {
                count += 1;
                if select != "COUNT" {
                    items.push(paths.as_ref().map_or_else(|| item.clone(), |p| project(&item, p)));
                }
            }
            if scanned == limit || bytes >= MAX_PAGE {
                let mut key = t.key_of(&whole);
                for k in index.into_iter().flat_map(|i| std::iter::once(&i.hash).chain(&i.range)) {
                    key.insert(k.name.clone(), whole[&k.name].clone());
                }
                last = Some(key);
                break;
            }
        }
        let mut out = json!({"Count": count, "ScannedCount": scanned});
        if select != "COUNT" {
            out["Items"] = json!(items);
        }
        if let Some(k) = last {
            out["LastEvaluatedKey"] = json!(k);
        }
        capacity(&mut out, input, &t, bytes, if input["ConsistentRead"] == true { 1.0 } else { 0.5 }, 4096);
        Ok(out)
    }

    // ---- streams ----

    pub fn streams(&self, op: &str, input: &Value, scope: &Scope) -> Result<Value> {
        let missing = || error("ResourceNotFoundException", "Requested resource not found: Stream not found");
        let find = |arn: &str| -> Result<Value> {
            let table = arn.split_once("/stream/").map_or("", |a| a.0);
            self.kv.get(TABLE, table)?.filter(|r| r["LatestStreamArn"] == arn).ok_or_else(missing)
        };
        let shard = |r: &Value| format!("shardId-{:020}-00000001", r["created"].as_i64().unwrap_or(0));
        let number = |seq: i64| format!("1{seq:020}");
        let parse = |v: &Value| v.as_str().and_then(|s| s.strip_prefix('1')?.parse::<i64>().ok()).ok_or_else(|| invalid("Invalid SequenceNumber"));
        let iterator = |arn: &str, after: i64| json!(B64.encode(json!([arn, after]).to_string()));
        match op {
            "ListStreams" => {
                let prefix = format!("arn:aws:dynamodb:{}:{}:", scope.region, scope.account());
                let all: Vec<_> = self.kv.list(TABLE)?.iter().filter(|r| r["LatestStreamArn"].as_str().is_some_and(|a| a.starts_with(&prefix)) && (input["TableName"].is_null() || r["TableName"] == input["TableName"]))
                    .map(|r| json!({"StreamArn": r["LatestStreamArn"], "TableName": r["TableName"], "StreamLabel": r["LatestStreamLabel"]})).collect();
                Ok(json!({"Streams": all}))
            }
            "DescribeStream" => {
                let arn = need(input, "StreamArn")?;
                let r = find(arn)?;
                let on = r["StreamSpecification"]["StreamEnabled"] == true;
                let (first, last): (Option<i64>, Option<i64>) = self.db().query_row("SELECT MIN(seq), MAX(seq) FROM records WHERE stream=?", [arn], |r| Ok((r.get(0)?, r.get(1)?)))?;
                let mut range = json!({"StartingSequenceNumber": number(first.unwrap_or(0))});
                if !on {
                    range["EndingSequenceNumber"] = json!(number(last.unwrap_or(0)));
                }
                let shards = if input["ExclusiveStartShardId"] == shard(&r).as_str() { json!([]) } else { json!([{"ShardId": shard(&r), "SequenceNumberRange": range}]) };
                Ok(json!({"StreamDescription": {
                    "StreamArn": arn, "StreamLabel": r["LatestStreamLabel"], "StreamStatus": if on { "ENABLED" } else { "DISABLED" }, "StreamViewType": r["stream_view"],
                    "CreationRequestDateTime": seconds(r["stream_created"].as_i64().unwrap_or(0)), "TableName": r["TableName"], "KeySchema": r["KeySchema"], "Shards": shards
                }}))
            }
            "GetShardIterator" => {
                let arn = need(input, "StreamArn")?;
                if input["ShardId"] != shard(&find(arn)?).as_str() {
                    return Err(error("ResourceNotFoundException", "Requested resource not found: Shard not found"));
                }
                let after = match need(input, "ShardIteratorType")? {
                    "TRIM_HORIZON" => 0,
                    "LATEST" => self.db().query_row("SELECT COALESCE(MAX(seq),0) FROM records", [], |r| r.get(0))?,
                    "AT_SEQUENCE_NUMBER" => parse(&input["SequenceNumber"])? - 1,
                    "AFTER_SEQUENCE_NUMBER" => parse(&input["SequenceNumber"])?,
                    _ => return Err(invalid("Invalid ShardIteratorType")),
                };
                Ok(json!({"ShardIterator": iterator(arn, after)}))
            }
            _ => {
                let v: Value = B64.decode(need(input, "ShardIterator")?).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
                let (Some(arn), Some(after)) = (v[0].as_str(), v[1].as_i64()) else { return Err(invalid("Invalid ShardIterator")) };
                let on = find(arn)?["StreamSpecification"]["StreamEnabled"] == true;
                let limit = input["Limit"].as_i64().unwrap_or(1000).clamp(1, 1000);
                let db = self.db();
                let mut s = db.prepare_cached("SELECT seq,body FROM records WHERE stream=? AND seq>? AND at>? ORDER BY seq LIMIT ?")?;
                let found = s.query_map(params![arn, after, now_ms() - DAY, limit], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
                let next = found.last().map_or(after, |f| f.0);
                let records: Vec<_> = found.iter().map(|(seq, body)| {
                    let mut v: Value = serde_json::from_str(body).unwrap_or_default();
                    v["dynamodb"]["SequenceNumber"] = json!(number(*seq));
                    v
                }).collect();
                let mut out = json!({"Records": records});
                // A closed stream ends once everything in it has been read.
                if on || !found.is_empty() {
                    out["NextShardIterator"] = iterator(arn, next);
                }
                Ok(out)
            }
        }
    }

    /// Creates a table and its first items, for the starting data file.
    pub fn seed(&self, input: &Value, scope: &Scope) -> Result<()> {
        let mut table = input.clone();
        let items = table.as_object_mut().and_then(|t| t.remove("Items"));
        if self.record(need(input, "TableName")?, scope)?.is_some() {
            return Ok(());
        }
        self.create(&table, scope)?;
        for i in items.as_ref().and_then(Value::as_array).into_iter().flatten() {
            self.write_one("PutItem", &json!({"TableName": table["TableName"], "Item": i}), scope).map_err(|e| e.0)?;
        }
        Ok(())
    }
}

fn set_stream(r: &mut Value, spec: &Value) {
    if spec["StreamEnabled"] == true {
        let label = iso(now_ms()).trim_end_matches('Z').to_string();
        r["LatestStreamArn"] = json!(format!("{}/stream/{label}", r["TableArn"].as_str().unwrap()));
        r["LatestStreamLabel"] = json!(label);
        r["stream_view"] = spec["StreamViewType"].clone();
        r["stream_created"] = json!(now_ms());
        r["StreamSpecification"] = spec.clone();
    } else {
        r["StreamSpecification"] = Value::Null;
    }
}

fn key_attributes(t: &Table) -> HashSet<&str> {
    t.key_names().into_iter().chain(t.indexes.iter().flat_map(|i| std::iter::once(&i.hash).chain(&i.range).map(|k| k.name.as_str()))).collect()
}

fn check_definitions(t: &Table, r: &Value) -> Result<()> {
    if r["AttributeDefinitions"].as_array().is_none_or(|d| d.len() != key_attributes(t).len()) {
        return Err(invalid("One or more parameter values were invalid: Number of attributes in KeySchema does not exactly match number of attributes defined in AttributeDefinitions"));
    }
    if t.indexes.iter().any(|i| !i.global && i.hash.name != t.hash.name) {
        return Err(invalid("One or more parameter values were invalid: Index KeySchema does not have the same leading hash key as table KeySchema"));
    }
    let mut names = HashSet::new();
    for i in &t.indexes {
        if !names.insert(&i.name) {
            return Err(invalid(format!("One or more parameter values were invalid: Duplicate index name: {}", i.name)));
        }
        if !matches!(i.projection["ProjectionType"].as_str(), Some("ALL" | "KEYS_ONLY" | "INCLUDE")) {
            return Err(invalid("One or more parameter values were invalid: Unknown ProjectionType"));
        }
    }
    Ok(())
}

/// Reads a key condition: the partition key must be equal to something, and the sort key may be limited.
fn key_condition(c: Cond, hash: &Key, range: Option<&Key>) -> Result<(Option<Vec<u8>>, Bound)> {
    let unsupported = || invalid("Query key condition not supported");
    let mut all = vec![];
    fn split(c: Cond, all: &mut Vec<Cond>) {
        match c {
            Cond::And(a, b) => {
                split(*a, all);
                split(*b, all);
            }
            c => all.push(c),
        }
    }
    split(c, &mut all);
    let (mut part, mut bound) = (None, Bound::None);
    let bytes = |k: &Key, o: &Operand| -> Result<Vec<u8>> {
        let Operand::Value(v) = o else { return Err(unsupported()) };
        if parts(v).0 != k.kind {
            return Err(invalid("One or more parameter values were invalid: Condition parameter type does not match schema type"));
        }
        checked_key(k, v)
    };
    for c in all {
        let on = match &c {
            Cond::Compare(_, Operand::Path(p), _) | Cond::Between(Operand::Path(p), ..) | Cond::BeginsWith(Operand::Path(p), _) if p.len() == 1 => match &p[0] {
                Part::Name(n) => n.clone(),
                _ => return Err(unsupported()),
            },
            _ => return Err(unsupported()),
        };
        if on == hash.name {
            match &c {
                Cond::Compare("=", _, v) if part.is_none() => part = Some(bytes(hash, v)?),
                _ => return Err(unsupported()),
            }
            continue;
        }
        let Some(k) = range.filter(|k| k.name == on) else {
            return Err(invalid(format!("Query condition missed key schema element: {}", range.map_or(&hash.name, |r| &r.name))));
        };
        if !matches!(bound, Bound::None) {
            return Err(invalid("KeyConditionExpressions must only contain one condition per key"));
        }
        bound = match &c {
            Cond::Compare(op, _, v) if *op != "<>" => Bound::Is(op, bytes(k, v)?),
            Cond::Between(_, a, b) => Bound::Between(bytes(k, a)?, bytes(k, b)?),
            Cond::BeginsWith(_, v) if k.kind != "N" => Bound::Prefix(bytes(k, v)?),
            _ => return Err(unsupported()),
        };
    }
    if part.is_none() {
        return Err(invalid(format!("Query condition missed key schema element: {}", hash.name)));
    }
    Ok((part, bound))
}

fn mentions(c: &Cond, name: &str) -> bool {
    let path = |p: &expr::Path| matches!(&p[0], Part::Name(n) if n == name);
    let op = |o: &Operand| matches!(o, Operand::Path(p) | Operand::Size(p) if path(p));
    match c {
        Cond::And(a, b) | Cond::Or(a, b) => mentions(a, name) || mentions(b, name),
        Cond::Not(a) => mentions(a, name),
        Cond::Compare(_, a, b) | Cond::BeginsWith(a, b) | Cond::Contains(a, b) => op(a) || op(b),
        Cond::Between(a, b, c) => op(a) || op(b) || op(c),
        Cond::In(a, all) => op(a) || all.iter().any(op),
        Cond::Exists(p, _) | Cond::Type(p, _) => path(p),
    }
}

/// Spreads partitions evenly over scan segments.
fn spread(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf29ce484222325, |h, x| (h ^ *x as u64).wrapping_mul(0x100000001b3)) >> 16
}

fn capacity(out: &mut Value, input: &Value, t: &Table, bytes: usize, each: f64, unit: usize) {
    if matches!(input["ReturnConsumedCapacity"].as_str(), Some("TOTAL" | "INDEXES")) {
        out["ConsumedCapacity"] = json!({"TableName": t.name, "CapacityUnits": bytes.div_ceil(unit).max(1) as f64 * each});
    }
}
