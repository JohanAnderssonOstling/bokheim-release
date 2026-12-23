//! Persistent provider caches.
pub(crate) const CACHE: &str = "
PRAGMA journal_mode=WAL;
CREATE TABLE IF NOT EXISTS audnexus_response(url TEXT PRIMARY KEY NOT NULL,bytes BLOB NOT NULL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS recording_match(key BLOB PRIMARY KEY NOT NULL,request BLOB NOT NULL,response BLOB NOT NULL) WITHOUT ROWID;
";
pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis().try_into().unwrap_or(i64::MAX)
}
