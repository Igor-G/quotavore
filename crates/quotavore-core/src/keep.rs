//! Answers that take work and hardly change, kept for a moment: the open app asks for
//! everything every 5 seconds, the agent every minute.

use rusqlite::Connection;
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

/// Kept in this process only, per database file (a database in memory is always asked again).
pub struct Keep<T>(Mutex<Option<HashMap<(String, String), (i64, T)>>>);

impl<T: Clone> Keep<T> {
    pub const fn new() -> Self {
        Keep(Mutex::new(None))
    }

    /// The answer `work` gave to `key` less than `secs` ago, or a new one. None isn't kept.
    pub fn get(&self, conn: &Connection, key: &str, now: i64, secs: i64, work: impl FnOnce() -> Option<T>) -> Option<T> {
        let Some(db) = conn.path().filter(|p| !p.is_empty()) else { return work() };
        let id = (db.to_owned(), key.to_owned());
        let fresh = |at: i64| (0..secs).contains(&(now - at));
        if let Some((_, v)) = self.0.lock().unwrap_or_else(PoisonError::into_inner).as_ref().and_then(|m| m.get(&id)).filter(|k| fresh(k.0)) {
            return Some(v.clone());
        }
        let v = work()?; // not under the lock: another thread's question doesn't wait for this one
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let kept = kept.get_or_insert_with(HashMap::new);
        kept.retain(|_, k| fresh(k.0));
        kept.insert(id, (now, v.clone()));
        Some(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_is_kept_for_its_time_and_per_database() {
        let dir = std::env::temp_dir().join(format!("quotavore-keep-{}", crate::wire::hex(&crate::wire::random_bytes::<6>())));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (Connection::open(dir.join("a.db")).unwrap(), Connection::open(dir.join("b.db")).unwrap());
        let k: Keep<i64> = Keep::new();
        assert_eq!(k.get(&a, "x", 100, 10, || None), None);
        assert_eq!(k.get(&a, "x", 100, 10, || Some(1)), Some(1), "nothing found isn't kept");
        assert_eq!(k.get(&a, "x", 109, 10, || Some(2)), Some(1));
        assert_eq!(k.get(&a, "y", 109, 10, || Some(3)), Some(3));
        assert_eq!(k.get(&b, "x", 109, 10, || Some(4)), Some(4));
        assert_eq!(k.get(&a, "x", 110, 10, || Some(5)), Some(5), "its time is over");
        assert_eq!(k.get(&a, "x", 90, 10, || Some(6)), Some(6), "the clock went back");
        let m = Connection::open_in_memory().unwrap();
        assert_eq!((k.get(&m, "x", 1, 10, || Some(7)), k.get(&m, "x", 1, 10, || Some(8))), (Some(7), Some(8)));
        drop((a, b)); // Windows deletes no open file
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
