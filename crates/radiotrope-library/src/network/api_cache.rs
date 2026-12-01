//! On-disk cache for station directory API responses
//!
//! Stores raw JSON response bodies under `<cache dir>/api/`, one file per
//! request, named by a hash of the request. An entry is fresh for the TTL the
//! caller passes; a stale entry is still used when the network request fails,
//! so the browser keeps working offline. Entries older than
//! [`API_CACHE_MAX_AGE`](crate::config::providers::API_CACHE_MAX_AGE) are
//! deleted by [`ApiCache::prune`], which the app runs at startup and once a
//! day.

use crate::config::caches::TEMP_FILE_MAX_AGE;
use crate::data::storage::ensure_cache_dir;
use crate::data::types::fnv1a;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// Cache of API response bodies in one directory
#[derive(Debug, Clone)]
pub struct ApiCache {
    dir: PathBuf,
}

impl ApiCache {
    /// Open the cache in the application cache directory
    ///
    /// Returns `None` when the cache directory cannot be created.
    pub fn open_default() -> Option<Self> {
        let dir = ensure_cache_dir().ok()?.join("api");
        Self::with_dir(dir)
    }

    /// Open a cache in `dir`, creating it if needed
    pub fn with_dir(dir: PathBuf) -> Option<Self> {
        fs::create_dir_all(&dir).ok()?;
        Some(Self { dir })
    }

    /// The directory holding the entries
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Body stored for `key` if it was written less than `ttl` ago
    pub fn get_fresh(&self, key: &str, ttl: Duration) -> Option<Vec<u8>> {
        let path = self.path(key);
        let age = age_of(&path)?;
        if age < ttl {
            fs::read(path).ok()
        } else {
            None
        }
    }

    /// Body stored for `key`, however old
    pub fn get_any(&self, key: &str) -> Option<Vec<u8>> {
        fs::read(self.path(key)).ok()
    }

    /// Store `body` for `key`, with no ETag. Failures are ignored: the
    /// cache is optional.
    pub fn put(&self, key: &str, body: &[u8]) {
        self.put_with_etag(key, body, None);
    }

    /// Store `body` for `key`, and the ETag the directory sent with it.
    ///
    /// The tag goes in a file of its own beside the body, with a hash of
    /// the body it belongs to: the body file stays plain JSON, which an
    /// older build reads as before. The body is written first, so a crash
    /// in between leaves a tag that no longer fits its body, and such a
    /// tag is never used (see [`etag`](Self::etag)).
    pub fn put_with_etag(&self, key: &str, body: &[u8], etag: Option<&str>) {
        if !self.write(&self.path(key), body) {
            return;
        }
        let tag_path = self.etag_path(key);
        match etag.filter(|tag| usable_etag(tag)) {
            Some(tag) => {
                let line = format!("{:016x} {tag}\n", fnv1a(body));
                self.write(&tag_path, line.as_bytes());
            }
            None => {
                let _ = fs::remove_file(tag_path);
            }
        }
    }

    /// The ETag stored for `key`, if it was stored with exactly `body`
    ///
    /// None when the directory sent no tag, when the body was replaced
    /// since (by a build that knows no tags, or half a write), or when
    /// the tag file is damaged. The request then goes out without
    /// `If-None-Match` and the whole answer comes back.
    pub fn etag(&self, key: &str, body: &[u8]) -> Option<String> {
        let line = fs::read_to_string(self.etag_path(key)).ok()?;
        let (hash, tag) = line.trim_end_matches('\n').split_once(' ')?;
        (hash == format!("{:016x}", fnv1a(body)) && usable_etag(tag)).then(|| tag.to_string())
    }

    /// Make `key`'s stored body count as written now: the directory said
    /// it hasn't changed (a 304)
    pub fn touch(&self, key: &str) {
        let now = SystemTime::now();
        for path in [self.path(key), self.etag_path(key)] {
            if let Ok(file) = fs::File::options().write(true).open(path) {
                let _ = file.set_modified(now);
            }
        }
    }

    /// Write then rename, so a reader never sees a half-written file.
    /// Each write has its own temp name: the UI and an agent can store
    /// the same request at once.
    fn write(&self, path: &Path, bytes: &[u8]) -> bool {
        static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = path.file_stem().unwrap_or_default().to_string_lossy();
        let tmp = self
            .dir
            .join(format!("{name}.{}.{n}.tmp", std::process::id()));
        let done = fs::write(&tmp, bytes).is_ok() && fs::rename(&tmp, path).is_ok();
        if !done {
            let _ = fs::remove_file(&tmp);
        }
        done
    }

    /// Delete entries older than `max_age`, and temp files a write left
    /// behind (a crash between the write and the rename)
    pub fn prune(&self, max_age: Duration) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let max_age = if path.extension().is_some_and(|e| e == "tmp") {
                max_age.min(TEMP_FILE_MAX_AGE)
            } else {
                max_age
            };
            if age_of(&path).is_some_and(|age| age >= max_age) {
                let _ = fs::remove_file(path);
            }
        }
    }

    fn path(&self, key: &str) -> PathBuf {
        self.dir
            .join(format!("{:016x}.json", fnv1a(key.as_bytes())))
    }

    fn etag_path(&self, key: &str) -> PathBuf {
        self.dir
            .join(format!("{:016x}.etag", fnv1a(key.as_bytes())))
    }
}

/// Whether `tag` can be stored on one line and sent back as a header: a
/// quoted tag, weak (`W/"…"`) or strong, of printable ASCII, not overlong
fn usable_etag(tag: &str) -> bool {
    let quoted = tag.strip_prefix("W/").unwrap_or(tag);
    (2..=200).contains(&quoted.len())
        && quoted.starts_with('"')
        && quoted.ends_with('"')
        && tag.bytes().all(|b| (0x21..0x7f).contains(&b))
}

/// Time since the file was last written
fn age_of(path: &Path) -> Option<Duration> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    // A timestamp in the future (clock change) counts as brand new
    Some(
        SystemTime::now()
            .duration_since(modified)
            .unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_cache(name: &str) -> ApiCache {
        let dir = std::env::temp_dir().join(format!(
            "radiotrope-api-cache-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        ApiCache::with_dir(dir).unwrap()
    }

    #[test]
    fn test_put_then_get_fresh() {
        let cache = temp_cache("fresh");
        cache.put("GET a", b"[1]");
        assert_eq!(
            cache.get_fresh("GET a", Duration::from_secs(60)).unwrap(),
            b"[1]"
        );
        assert!(cache.get_fresh("GET b", Duration::from_secs(60)).is_none());
        let _ = fs::remove_dir_all(cache.dir());
    }

    #[test]
    fn test_expired_entry_is_stale_but_available() {
        let cache = temp_cache("stale");
        cache.put("GET a", b"[1]");
        assert!(cache.get_fresh("GET a", Duration::ZERO).is_none());
        assert_eq!(cache.get_any("GET a").unwrap(), b"[1]");
        let _ = fs::remove_dir_all(cache.dir());
    }

    #[test]
    fn test_prune_removes_old_entries() {
        let cache = temp_cache("prune");
        cache.put("GET a", b"[1]");
        cache.prune(Duration::from_secs(3600));
        assert!(cache.get_any("GET a").is_some());
        cache.prune(Duration::ZERO);
        assert!(cache.get_any("GET a").is_none());
        let _ = fs::remove_dir_all(cache.dir());
    }

    #[test]
    fn writes_leave_no_temp_files_and_prune_removes_stale_ones() {
        let cache = temp_cache("tmp");
        cache.put("GET a", b"[1]");
        cache.put("GET a", b"[2]");
        let names = || -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(cache.dir())
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        assert_eq!(names().len(), 1);
        assert_eq!(cache.get_any("GET a").unwrap(), b"[2]");

        // What a crash between write and rename leaves: kept while it may
        // still be renamed, removed once it is old
        let fresh = cache.dir().join("0000000000000001.1.0.tmp");
        let stale = cache.dir().join("0000000000000002.1.0.tmp");
        fs::write(&fresh, b"[").unwrap();
        fs::write(&stale, b"[").unwrap();
        fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(SystemTime::now() - TEMP_FILE_MAX_AGE - Duration::from_secs(1))
            .unwrap();
        cache.prune(Duration::from_secs(3600));
        assert!(fresh.exists());
        assert!(!stale.exists());
        assert!(cache.get_any("GET a").is_some());
        let _ = fs::remove_dir_all(cache.dir());
    }

    #[test]
    fn an_etag_is_kept_with_the_body_it_came_with() {
        let cache = temp_cache("etag");
        let weak = "W/\"0123456789abcdef0123456789abcdef\"";
        cache.put_with_etag("GET a", b"[1]", Some(weak));
        assert_eq!(cache.etag("GET a", b"[1]").as_deref(), Some(weak));
        // The body file is the plain answer, as before
        assert_eq!(cache.get_any("GET a").unwrap(), b"[1]");
        // Another body under the same key (an older build wrote it): the
        // tag isn't its tag
        assert_eq!(cache.etag("GET a", b"[2]"), None);
        // An answer without a tag takes the old tag away
        cache.put("GET a", b"[1]");
        assert_eq!(cache.etag("GET a", b"[1]"), None);
        // Tags that couldn't be sent back as they came are not stored
        for bad in ["", "abc", "\"a b\"", "\"a\nb\"", "W/abc"] {
            cache.put_with_etag("GET a", b"[1]", Some(bad));
            assert_eq!(cache.etag("GET a", b"[1]"), None, "{bad:?}");
        }
        // A damaged tag file is no tag
        cache.put_with_etag("GET a", b"[1]", Some(weak));
        fs::write(cache.etag_path("GET a"), b"\xff\xfe").unwrap();
        assert_eq!(cache.etag("GET a", b"[1]"), None);
        let _ = fs::remove_dir_all(cache.dir());
    }

    #[test]
    fn a_touched_entry_is_fresh_again() {
        let cache = temp_cache("touch");
        cache.put_with_etag("GET a", b"[1]", Some("\"t\""));
        let old = SystemTime::now() - Duration::from_secs(3600);
        for entry in fs::read_dir(cache.dir()).unwrap().flatten() {
            let file = fs::File::options().write(true).open(entry.path()).unwrap();
            file.set_modified(old).unwrap();
        }
        assert!(cache.get_fresh("GET a", Duration::from_secs(60)).is_none());
        cache.touch("GET a");
        assert!(cache.get_fresh("GET a", Duration::from_secs(60)).is_some());
        // The tag file too, so the trim by age keeps the pair together
        cache.prune(Duration::from_secs(60));
        assert_eq!(cache.etag("GET a", b"[1]").as_deref(), Some("\"t\""));
        // Touching what isn't there makes nothing
        cache.touch("GET b");
        assert!(cache.get_any("GET b").is_none());
        let _ = fs::remove_dir_all(cache.dir());
    }

    #[test]
    fn test_keys_map_to_distinct_files() {
        let cache = temp_cache("keys");
        assert_ne!(cache.path("GET a"), cache.path("GET b"));
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
    }
}
