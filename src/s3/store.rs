//! Durable S3 state: metadata in SQLite, object bodies as files.
use crate::{
    checksum::Alg,
    error::{AwsError, Result, err},
    util::now_ms,
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Checksum {
    pub alg: Alg,
    pub value: String,
    /// False for multipart checksums made from the parts' checksums.
    pub full: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Object {
    pub key: String,
    pub version_id: String,
    pub delete_marker: bool,
    pub size: u64,
    pub etag: String,
    pub modified: i64,
    pub blob: String,
    pub attrs: Attrs,
    pub checksum: Option<Checksum>,
    pub restored_until: Option<i64>,
}

/// Everything a client chooses about an object besides its bytes.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Attrs {
    pub headers: BTreeMap<String, String>,
    pub storage_class: String,
    pub tags: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct Upload {
    pub id: String,
    pub key: String,
    pub created: i64,
    pub attrs: Attrs,
    pub alg: Option<Alg>,
    pub full_checksum: bool,
}

#[derive(Clone, Debug)]
pub struct Part {
    pub num: u32,
    pub size: u64,
    pub etag: String,
    pub blob: String,
    pub checksum: Option<Checksum>,
    pub modified: i64,
}

#[derive(Default)]
pub struct WriteCond {
    pub if_none_match: bool,
    pub if_match: Option<String>,
}

pub struct Bucket {
    pub name: String,
    pub region: String,
    pub created: i64,
    pub versioning: String,
}

pub struct Deleted {
    pub version_id: Option<String>,
    pub delete_marker: bool,
}

pub struct Store {
    db: Mutex<Connection>,
    blobs: PathBuf,
    /// Where notifications go; set once everything has started.
    pub targets: std::sync::OnceLock<std::sync::Arc<crate::targets::Targets>>,
    /// Held for the life of the process so two emulators never share a folder.
    _lock: File,
}

/// A body file that is deleted again unless its metadata gets committed.
pub struct PendingBlob {
    pub name: String,
    pub path: PathBuf,
    keep: bool,
}
impl PendingBlob {
    fn commit(mut self) {
        self.keep = true;
    }
}
impl Drop for PendingBlob {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(&self.path);
        }
    }
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS buckets(
  name TEXT PRIMARY KEY, region TEXT NOT NULL, created INTEGER NOT NULL, versioning TEXT NOT NULL DEFAULT '');
CREATE TABLE IF NOT EXISTS bucket_config(
  bucket TEXT NOT NULL REFERENCES buckets(name) ON DELETE CASCADE, kind TEXT NOT NULL, body TEXT NOT NULL,
  PRIMARY KEY(bucket, kind));
CREATE TABLE IF NOT EXISTS objects(
  seq INTEGER PRIMARY KEY AUTOINCREMENT, bucket TEXT NOT NULL REFERENCES buckets(name),
  key TEXT NOT NULL, version_id TEXT NOT NULL, delete_marker INTEGER NOT NULL, size INTEGER NOT NULL,
  etag TEXT NOT NULL, modified INTEGER NOT NULL, blob TEXT NOT NULL, attrs TEXT NOT NULL,
  checksum TEXT NOT NULL, restored_until INTEGER, UNIQUE(bucket, key, version_id));
CREATE INDEX IF NOT EXISTS objects_by_key ON objects(bucket, key, seq);
CREATE TABLE IF NOT EXISTS uploads(
  id TEXT PRIMARY KEY, bucket TEXT NOT NULL REFERENCES buckets(name) ON DELETE CASCADE, key TEXT NOT NULL,
  created INTEGER NOT NULL, attrs TEXT NOT NULL, alg TEXT NOT NULL, full_checksum INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS parts(
  upload TEXT NOT NULL REFERENCES uploads(id) ON DELETE CASCADE, num INTEGER NOT NULL, size INTEGER NOT NULL,
  etag TEXT NOT NULL, blob TEXT NOT NULL, checksum TEXT NOT NULL, modified INTEGER NOT NULL,
  PRIMARY KEY(upload, num));
";

const OBJ: &str = "key, version_id, delete_marker, size, etag, modified, blob, attrs, checksum, restored_until";

fn json<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).expect("plain data always serializes")
}

fn from_json<T: serde::de::DeserializeOwned>(r: &Row, i: usize) -> rusqlite::Result<T> {
    serde_json::from_str(&r.get::<_, String>(i)?)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, Box::new(e)))
}

fn object(r: &Row) -> rusqlite::Result<Object> {
    Ok(Object {
        key: r.get(0)?,
        version_id: r.get(1)?,
        delete_marker: r.get(2)?,
        size: r.get::<_, i64>(3)? as u64,
        etag: r.get(4)?,
        modified: r.get(5)?,
        blob: r.get(6)?,
        attrs: from_json(r, 7)?,
        checksum: from_json(r, 8)?,
        restored_until: r.get(9)?,
    })
}

fn upload(r: &Row) -> rusqlite::Result<Upload> {
    Ok(Upload {
        id: r.get(0)?,
        key: r.get(1)?,
        created: r.get(2)?,
        attrs: from_json(r, 3)?,
        alg: from_json(r, 4)?,
        full_checksum: r.get(5)?,
    })
}

fn latest(db: &Connection, bucket: &str, key: &str) -> Result<Option<Object>> {
    Ok(db
        .prepare_cached(&format!("SELECT {OBJ} FROM objects WHERE bucket=? AND key=? ORDER BY seq DESC LIMIT 1"))?
        .query_row(params![bucket, key], object)
        .optional()?)
}

fn versioning(db: &Connection, bucket: &str) -> Result<String> {
    db.query_row("SELECT versioning FROM buckets WHERE name=?", [bucket], |r| r.get(0))
        .optional()?
        .ok_or_else(|| AwsError::new(404, "NoSuchBucket", "The specified bucket does not exist"))
}

pub fn no_such_upload() -> AwsError {
    AwsError::new(404, "NoSuchUpload", "The specified upload does not exist. The upload ID may be invalid, or the upload may have been aborted or completed.")
}

fn remove_version(tx: &Transaction, bucket: &str, key: &str, version: &str) -> Result<Option<Object>> {
    Ok(tx
        .query_row(
            &format!("DELETE FROM objects WHERE bucket=? AND key=? AND version_id=? RETURNING {OBJ}"),
            params![bucket, key, version],
            object,
        )
        .optional()?)
}

fn insert(tx: &Transaction, bucket: &str, o: &Object) -> Result<()> {
    tx.execute(
        "INSERT INTO objects(bucket, key, version_id, delete_marker, size, etag, modified, blob, attrs, checksum, restored_until)
         VALUES(?,?,?,?,?,?,?,?,?,?,?)",
        params![bucket, o.key, o.version_id, o.delete_marker, o.size as i64, o.etag, o.modified, o.blob,
                json(&o.attrs), json(&o.checksum), o.restored_until],
    )?;
    Ok(())
}

fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

impl Store {
    pub fn open(data_dir: &Path) -> Result<Store> {
        let root = data_dir.join("s3");
        let blobs = root.join("blobs");
        fs::create_dir_all(&blobs)?;
        let lock = File::create(root.join("lock"))?;
        if lock.try_lock().is_err() {
            return err(500, "InternalError", format!("{} is already in use by another running emulator", data_dir.display()));
        }
        let db = Connection::open(root.join("meta.db"))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;")?;
        db.execute_batch(SCHEMA)?;
        let store = Store { db: Mutex::new(db), blobs, targets: Default::default(), _lock: lock };
        store.sweep()?;
        Ok(store)
    }

    /// Removes body files left behind by a crash in the middle of an upload.
    fn sweep(&self) -> Result<()> {
        let db = self.db();
        let used: HashSet<String> = db
            .prepare("SELECT blob FROM objects UNION SELECT blob FROM parts")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for entry in fs::read_dir(&self.blobs)? {
            let entry = entry?;
            if !entry.file_name().to_str().is_some_and(|n| used.contains(n)) {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        // A panic while holding the lock rolls its transaction back, so the data is still sound.
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn new_blob(&self) -> PendingBlob {
        let name = new_id();
        PendingBlob { path: self.blobs.join(&name), name, keep: false }
    }

    pub fn blob_path(&self, name: &str) -> PathBuf {
        self.blobs.join(name)
    }

    fn drop_blobs<'a>(&self, names: impl IntoIterator<Item = &'a str>) {
        for n in names.into_iter().filter(|n| !n.is_empty()) {
            let _ = fs::remove_file(self.blobs.join(n));
        }
    }

    // ---- buckets ----

    pub fn create_bucket(&self, name: &str, region: &str) -> Result<()> {
        let added = self.db().execute(
            "INSERT OR IGNORE INTO buckets(name, region, created) VALUES(?,?,?)",
            params![name, region, now_ms()],
        )?;
        // us-east-1 lets you create a bucket you already own again.
        if added == 0 && (region != "us-east-1" || self.bucket(name)?.region != region) {
            return err(409, "BucketAlreadyOwnedByYou", "Your previous request to create the named bucket succeeded and you already own it.");
        }
        Ok(())
    }

    pub fn buckets(&self) -> Result<Vec<Bucket>> {
        Ok(self
            .db()
            .prepare("SELECT name, region, created, versioning FROM buckets ORDER BY name")?
            .query_map([], |r| Ok(Bucket { name: r.get(0)?, region: r.get(1)?, created: r.get(2)?, versioning: r.get(3)? }))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn bucket(&self, name: &str) -> Result<Bucket> {
        self.db()
            .query_row("SELECT name, region, created, versioning FROM buckets WHERE name=?", [name], |r| {
                Ok(Bucket { name: r.get(0)?, region: r.get(1)?, created: r.get(2)?, versioning: r.get(3)? })
            })
            .optional()?
            .ok_or_else(|| AwsError::new(404, "NoSuchBucket", "The specified bucket does not exist"))
    }

    pub fn delete_bucket(&self, name: &str) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        versioning(&tx, name)?;
        if tx.query_row("SELECT EXISTS(SELECT 1 FROM objects WHERE bucket=?)", [name], |r| r.get(0))? {
            return err(409, "BucketNotEmpty", "The bucket you tried to delete is not empty. You must delete all versions in the bucket.");
        }
        let blobs: Vec<String> = tx
            .prepare("SELECT blob FROM parts JOIN uploads ON upload=id WHERE bucket=?")?
            .query_map([name], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        tx.execute("DELETE FROM buckets WHERE name=?", [name])?;
        tx.commit()?;
        self.drop_blobs(blobs.iter().map(String::as_str));
        Ok(())
    }

    pub fn set_versioning(&self, bucket: &str, status: &str) -> Result<()> {
        self.db().execute("UPDATE buckets SET versioning=? WHERE name=?", [status, bucket])?;
        Ok(())
    }

    pub fn config(&self, bucket: &str, kind: &str) -> Result<Option<String>> {
        Ok(self
            .db()
            .query_row("SELECT body FROM bucket_config WHERE bucket=? AND kind=?", [bucket, kind], |r| r.get(0))
            .optional()?)
    }

    pub fn set_config(&self, bucket: &str, kind: &str, body: Option<&str>) -> Result<()> {
        let db = self.db();
        match body {
            Some(b) => db.execute("INSERT OR REPLACE INTO bucket_config VALUES(?,?,?)", [bucket, kind, b])?,
            None => db.execute("DELETE FROM bucket_config WHERE bucket=? AND kind=?", [bucket, kind])?,
        };
        Ok(())
    }

    // ---- objects ----

    /// Finds an object version, or the latest one when no version is named.
    pub fn find(&self, bucket: &str, key: &str, version: Option<&str>) -> Result<Object> {
        let db = self.db();
        versioning(&db, bucket)?;
        match version {
            None => latest(&db, bucket, key)?
                .ok_or_else(|| AwsError::new(404, "NoSuchKey", "The specified key does not exist.")),
            Some(v) => db
                .query_row(
                    &format!("SELECT {OBJ} FROM objects WHERE bucket=? AND key=? AND version_id=?"),
                    [bucket, key, v],
                    object,
                )
                .optional()?
                .ok_or_else(|| AwsError::new(404, "NoSuchVersion", "The specified version does not exist.")),
        }
    }

    fn put_in(&self, tx: &Transaction, bucket: &str, o: &mut Object, cond: &WriteCond) -> Result<Option<Object>> {
        let status = versioning(tx, bucket)?;
        let current = latest(tx, bucket, &o.key)?.filter(|c| !c.delete_marker);
        if cond.if_none_match && current.is_some() {
            return err(412, "PreconditionFailed", "At least one of the pre-conditions you specified did not hold");
        }
        if let Some(want) = &cond.if_match {
            match &current {
                None => return err(404, "NoSuchKey", "The specified key does not exist."),
                Some(c) if c.etag != want.trim_matches('"') => {
                    return err(412, "PreconditionFailed", "At least one of the pre-conditions you specified did not hold");
                }
                _ => {}
            }
        }
        o.modified = now_ms();
        let replaced = if status == "Enabled" {
            o.version_id = new_id();
            None
        } else {
            o.version_id = "null".into();
            remove_version(tx, bucket, &o.key, "null")?
        };
        insert(tx, bucket, o)?;
        Ok(replaced)
    }

    pub fn put(&self, bucket: &str, mut o: Object, blob: PendingBlob, cond: &WriteCond) -> Result<Object> {
        o.blob = blob.name.clone();
        let mut db = self.db();
        let tx = db.transaction()?;
        let replaced = self.put_in(&tx, bucket, &mut o, cond)?;
        tx.commit()?;
        blob.commit();
        self.drop_blobs(replaced.iter().map(|r| r.blob.as_str()));
        Ok(o)
    }

    pub fn delete(&self, bucket: &str, key: &str, version: Option<&str>) -> Result<Deleted> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let status = versioning(&tx, bucket)?;
        let (removed, out) = match version {
            Some(v) => {
                let gone = remove_version(&tx, bucket, key, v)?;
                let marker = gone.as_ref().is_some_and(|g| g.delete_marker);
                (gone, Deleted { version_id: Some(v.into()), delete_marker: marker })
            }
            None if status.is_empty() => {
                (remove_version(&tx, bucket, key, "null")?, Deleted { version_id: None, delete_marker: false })
            }
            None => {
                let (id, gone) = if status == "Enabled" {
                    (new_id(), None)
                } else {
                    ("null".into(), remove_version(&tx, bucket, key, "null")?)
                };
                let marker = Object {
                    key: key.into(), version_id: id.clone(), delete_marker: true, modified: now_ms(), ..Default::default()
                };
                insert(&tx, bucket, &marker)?;
                (gone, Deleted { version_id: Some(id), delete_marker: true })
            }
        };
        tx.commit()?;
        self.drop_blobs(removed.iter().map(|r| r.blob.as_str()));
        Ok(out)
    }

    pub fn set_tags(&self, bucket: &str, o: &Object, tags: Vec<(String, String)>) -> Result<()> {
        let attrs = Attrs { tags, ..o.attrs.clone() };
        self.db().execute(
            "UPDATE objects SET attrs=? WHERE bucket=? AND key=? AND version_id=?",
            params![json(&attrs), bucket, o.key, o.version_id],
        )?;
        Ok(())
    }

    pub fn set_restored(&self, bucket: &str, o: &Object, until: i64) -> Result<()> {
        self.db().execute(
            "UPDATE objects SET restored_until=? WHERE bucket=? AND key=? AND version_id=?",
            params![until, bucket, o.key, o.version_id],
        )?;
        Ok(())
    }

    /// Walks current objects in key order from `from` until `visit` returns false.
    pub fn walk(&self, bucket: &str, from: &str, mut visit: impl FnMut(Object) -> bool) -> Result<()> {
        let db = self.db();
        let mut q = db.prepare_cached(&format!(
            "SELECT {OBJ} FROM objects o WHERE bucket=?1 AND key>=?2 AND delete_marker=0
             AND seq=(SELECT max(seq) FROM objects WHERE bucket=?1 AND key=o.key) ORDER BY key"
        ))?;
        let mut rows = q.query([bucket, from])?;
        while let Some(r) = rows.next()? {
            if !visit(object(r)?) {
                break;
            }
        }
        Ok(())
    }

    /// Walks every version, newest first within a key. The flag marks the latest.
    pub fn walk_versions(&self, bucket: &str, from: &str, mut visit: impl FnMut(Object, bool) -> bool) -> Result<()> {
        let db = self.db();
        let mut q = db.prepare_cached(&format!(
            "SELECT {OBJ} FROM objects WHERE bucket=? AND key>=? ORDER BY key, seq DESC"
        ))?;
        let mut rows = q.query([bucket, from])?;
        let mut previous: Option<String> = None;
        while let Some(r) = rows.next()? {
            let o = object(r)?;
            let is_latest = previous.as_ref() != Some(&o.key);
            previous = Some(o.key.clone());
            if !visit(o, is_latest) {
                break;
            }
        }
        Ok(())
    }

    // ---- multipart uploads ----

    pub fn create_upload(&self, bucket: &str, key: &str, attrs: &Attrs, alg: Option<Alg>, full: bool) -> Result<String> {
        let id = new_id();
        self.db().execute(
            "INSERT INTO uploads VALUES(?,?,?,?,?,?,?)",
            params![id, bucket, key, now_ms(), json(attrs), json(&alg), full],
        )?;
        Ok(id)
    }

    pub fn upload(&self, bucket: &str, key: &str, id: &str) -> Result<Upload> {
        self.db()
            .query_row(
                "SELECT id, key, created, attrs, alg, full_checksum FROM uploads WHERE id=? AND bucket=? AND key=?",
                [id, bucket, key],
                upload,
            )
            .optional()?
            .ok_or_else(no_such_upload)
    }

    pub fn uploads(&self, bucket: &str) -> Result<Vec<Upload>> {
        Ok(self
            .db()
            .prepare("SELECT id, key, created, attrs, alg, full_checksum FROM uploads WHERE bucket=? ORDER BY key, created")?
            .query_map([bucket], upload)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn put_part(&self, upload: &str, mut p: Part, blob: PendingBlob) -> Result<Part> {
        p.blob = blob.name.clone();
        let mut db = self.db();
        let tx = db.transaction()?;
        if !tx.query_row("SELECT EXISTS(SELECT 1 FROM uploads WHERE id=?)", [upload], |r| r.get::<_, bool>(0))? {
            return Err(no_such_upload());
        }
        let old: Option<String> = tx
            .query_row("SELECT blob FROM parts WHERE upload=? AND num=?", params![upload, p.num], |r| r.get(0))
            .optional()?;
        tx.execute(
            "INSERT OR REPLACE INTO parts VALUES(?,?,?,?,?,?,?)",
            params![upload, p.num, p.size as i64, p.etag, p.blob, json(&p.checksum), p.modified],
        )?;
        tx.commit()?;
        blob.commit();
        self.drop_blobs(old.as_deref());
        Ok(p)
    }

    pub fn parts(&self, upload: &str) -> Result<Vec<Part>> {
        Ok(self
            .db()
            .prepare("SELECT num, size, etag, blob, checksum, modified FROM parts WHERE upload=? ORDER BY num")?
            .query_map([upload], |r| {
                Ok(Part {
                    num: r.get(0)?,
                    size: r.get::<_, i64>(1)? as u64,
                    etag: r.get(2)?,
                    blob: r.get(3)?,
                    checksum: from_json(r, 4)?,
                    modified: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Ends an upload. With an object, that object is published in the same transaction.
    pub fn finish_upload(&self, bucket: &str, id: &str, publish: Option<(Object, PendingBlob, WriteCond)>) -> Result<Option<Object>> {
        let mut db = self.db();
        let tx = db.transaction()?;
        // Listed in the same transaction, so a part that arrives now is not left behind.
        let part_blobs: Vec<String> =
            tx.prepare("SELECT blob FROM parts WHERE upload=?")?.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        if tx.execute("DELETE FROM uploads WHERE id=?", [id])? == 0 {
            return Err(no_such_upload());
        }
        let mut replaced = None;
        let mut done = None;
        if let Some((mut o, blob, cond)) = publish {
            o.blob = blob.name.clone();
            replaced = self.put_in(&tx, bucket, &mut o, &cond)?;
            done = Some((o, blob));
        }
        tx.commit()?;
        let out = done.map(|(o, blob)| {
            blob.commit();
            o
        });
        self.drop_blobs(part_blobs.iter().map(String::as_str).chain(replaced.iter().map(|r| r.blob.as_str())));
        Ok(out)
    }
}
