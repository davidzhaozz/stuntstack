//! Small JSON records for services whose data is mostly settings.
use crate::error::Result;
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use std::{path::Path, sync::{Mutex, MutexGuard}};

pub struct Kv(Mutex<Connection>);

impl Kv {
    pub fn open(data_dir: &Path) -> Result<Kv> {
        let db = Connection::open(data_dir.join("state.db"))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
            CREATE TABLE IF NOT EXISTS records(kind TEXT NOT NULL, id TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY(kind, id));")?;
        Ok(Kv(Mutex::new(db)))
    }
    fn db(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn get(&self, kind: &str, id: &str) -> Result<Option<Value>> {
        let text: Option<String> =
            self.db().query_row("SELECT body FROM records WHERE kind=? AND id=?", [kind, id], |r| r.get(0)).optional()?;
        Ok(text.and_then(|t| serde_json::from_str(&t).ok()))
    }
    pub fn put(&self, kind: &str, id: &str, body: &Value) -> Result<()> {
        self.db().execute("INSERT OR REPLACE INTO records VALUES(?,?,?)", [kind, id, &body.to_string()])?;
        Ok(())
    }
    pub fn delete(&self, kind: &str, id: &str) -> Result<()> {
        self.db().execute("DELETE FROM records WHERE kind=? AND id=?", [kind, id])?;
        Ok(())
    }
    /// Forgets everything of one kind.
    pub fn clear(&self, kind: &str) -> Result<()> {
        self.db().execute("DELETE FROM records WHERE kind=?", [kind])?;
        Ok(())
    }
    /// Those whose ID begins with `prefix`, in order.
    pub fn under(&self, kind: &str, prefix: &str) -> Result<Vec<Value>> {
        let db = self.db();
        let mut q = db.prepare("SELECT body FROM records WHERE kind=?1 AND id>=?2 AND substr(id,1,length(?2))=?2 ORDER BY id")?;
        let rows = q.query_map([kind, prefix], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows.iter().filter_map(|t| serde_json::from_str(t).ok()).collect())
    }
    pub fn list(&self, kind: &str) -> Result<Vec<Value>> {
        let db = self.db();
        let mut q = db.prepare("SELECT body FROM records WHERE kind=? ORDER BY id")?;
        let rows = q.query_map([kind], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows.iter().filter_map(|t| serde_json::from_str(t).ok()).collect())
    }
}
