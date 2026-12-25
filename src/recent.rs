//! A short in-memory history of what was sent where, for the web interface.
use serde_json::{Value, json};
use std::{collections::VecDeque, sync::{Mutex, MutexGuard}};

#[derive(Default)]
pub struct Recent(Mutex<VecDeque<Value>>);

impl Recent {
    fn all(&self) -> MutexGuard<'_, VecDeque<Value>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn add(&self, id: &str, mut entry: Value) {
        entry["id"] = json!(id);
        entry["deliveries"] = json!([]);
        let mut all = self.all();
        all.push_front(entry);
        all.truncate(100);
    }
    pub fn delivered(&self, id: &str, to: &str, by: Option<&str>, error: Option<&str>) {
        if let Some(e) = self.all().iter_mut().find(|e| e["id"] == id) {
            e["deliveries"].as_array_mut().unwrap().push(json!({"to": to, "by": by, "error": error}));
        }
    }
    pub fn list(&self) -> Value {
        json!(self.all().iter().collect::<Vec<_>>())
    }
}
