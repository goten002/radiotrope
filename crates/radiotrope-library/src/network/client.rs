//! Shared HTTP client wrapper
//!
//! Thin wrapper around `reqwest::blocking::Client` that centralizes
//! User-Agent and timeout configuration.

use super::api_cache::ApiCache;
use crate::error::{AppError, Result};
use radiotrope::config::network::{user_agent, CONNECT_TIMEOUT_SECS, READ_TIMEOUT_SECS};
use serde::de::DeserializeOwned;
use std::sync::OnceLock;
use std::time::Duration;

/// Shared HTTP client with standard configuration
pub struct HttpClient {
    inner: reqwest::blocking::Client,
    cache: Option<ApiCache>,
}

impl HttpClient {
    /// Create a new client with default Radiotrope settings
    ///
    /// It asks for gzip, which the directory answers with: a page of 100
    /// stations is 13 KB instead of 88 KB. The body is unpacked before
    /// anything here sees it, so the cache holds plain JSON as before.
    /// The clients that fetch streams, logos and updates ask for none
    /// (`.gzip(false)`): what they fetch is compressed already.
    pub fn new() -> Result<Self> {
        let inner = reqwest::blocking::Client::builder()
            .gzip(true)
            .user_agent(user_agent())
            .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
            .timeout(Duration::from_secs(READ_TIMEOUT_SECS))
            .build()?;
        Ok(Self { inner, cache: None })
    }

    /// A client sharing one connection pool with every other `shared()` client
    ///
    /// Reusing the pool keeps connections (and their TLS sessions) open between
    /// requests, instead of a new handshake for every search.
    pub fn shared() -> Result<Self> {
        static SHARED: OnceLock<reqwest::blocking::Client> = OnceLock::new();
        if let Some(inner) = SHARED.get() {
            return Ok(Self {
                inner: inner.clone(),
                cache: None,
            });
        }
        let client = Self::new()?;
        let inner = SHARED.get_or_init(|| client.inner).clone();
        Ok(Self { inner, cache: None })
    }

    /// Use `cache` for the `*_cached` requests
    pub fn with_cache(mut self, cache: Option<ApiCache>) -> Self {
        self.cache = cache;
        self
    }

    /// GET a URL and deserialize the JSON response
    pub fn get_json<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
        let resp = self.inner.get(url).send()?;
        let data = resp.json::<T>()?;
        Ok(data)
    }

    /// POST form-encoded data and deserialize the JSON response
    pub fn post_form_json<T: DeserializeOwned>(
        &self,
        url: &str,
        params: &[(&str, &str)],
    ) -> Result<T> {
        let resp = self.inner.post(url).form(params).send()?;
        let data = resp.json::<T>()?;
        Ok(data)
    }

    /// Like [`get_json`](Self::get_json), but answered from the cache while
    /// the stored response is younger than `ttl`
    pub fn get_json_cached<T: DeserializeOwned>(&self, url: &str, ttl: Duration) -> Result<T> {
        self.cached(&format!("GET {url}"), ttl, || self.inner.get(url))
    }

    /// Like [`post_form_json`](Self::post_form_json), but answered from the
    /// cache while the stored response is younger than `ttl`
    pub fn post_form_json_cached<T: DeserializeOwned>(
        &self,
        url: &str,
        params: &[(&str, &str)],
        ttl: Duration,
    ) -> Result<T> {
        let body = params
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");
        self.cached(&format!("POST {url} {body}"), ttl, || {
            self.inner.post(url).form(params)
        })
    }

    /// Serve `key` from the cache if fresh; otherwise send the request and
    /// store the response. If the request fails or its answer isn't the
    /// JSON expected, fall back to a stale entry.
    fn cached<T: DeserializeOwned>(
        &self,
        key: &str,
        ttl: Duration,
        request: impl FnOnce() -> reqwest::blocking::RequestBuilder,
    ) -> Result<T> {
        self.get_or_fetch(key, ttl, || fetch_json(request()))
    }

    /// Serve `key` from the cache if fresh; otherwise `fetch` the answer
    /// and store its body. If fetching fails, fall back to a stale entry.
    ///
    /// `fetch` parses the answer itself (see [`fetch_json`]), so a caller
    /// trying several servers can move on from one whose answer isn't
    /// the JSON expected, and only a parsed answer is stored.
    pub fn get_or_fetch<T: DeserializeOwned>(
        &self,
        key: &str,
        ttl: Duration,
        fetch: impl FnOnce() -> Result<(T, Vec<u8>)>,
    ) -> Result<T> {
        self.get_or_revalidate(key, ttl, |_| {
            fetch().map(|(data, body)| Fetched::New {
                data,
                body,
                etag: None,
            })
        })
    }

    /// Like [`get_or_fetch`](Self::get_or_fetch), for a server that sends
    /// ETags: an entry past its `ttl` is asked about, not asked for.
    ///
    /// `fetch` gets the ETag stored with the entry, to send as
    /// `If-None-Match` (see [`fetch_json_if_changed`]). When the server
    /// answers that nothing changed, the stored entry is served and counts
    /// as written now. `fetch` gets no tag when there is nothing stored
    /// that a 304 could stand for: no entry, one that no longer reads as
    /// `T`, or one stored without a tag.
    pub fn get_or_revalidate<T: DeserializeOwned>(
        &self,
        key: &str,
        ttl: Duration,
        fetch: impl FnOnce(Option<&str>) -> Result<Fetched<T>>,
    ) -> Result<T> {
        let unasked = || AppError::InvalidResponse("Not modified, but nothing was stored".into());
        let Some(cache) = &self.cache else {
            return match fetch(None)? {
                Fetched::New { data, .. } => Ok(data),
                Fetched::Unchanged => Err(unasked()),
            };
        };
        if let Some(data) = cache.get_fresh(key, ttl).and_then(|b| parse(&b).ok()) {
            return Ok(data);
        }
        let stored = cache
            .get_any(key)
            .and_then(|body| parse::<T>(&body).ok().map(|data| (data, body)));
        let etag = stored.as_ref().and_then(|(_, body)| cache.etag(key, body));
        match fetch(etag.as_deref()) {
            Ok(Fetched::New { data, body, etag }) => {
                cache.put_with_etag(key, &body, etag.as_deref());
                Ok(data)
            }
            Ok(Fetched::Unchanged) => match stored {
                Some((data, _)) if etag.is_some() => {
                    cache.touch(key);
                    Ok(data)
                }
                // A 304 nobody asked for: an error, answered like any
                // other with what is stored
                stored => stored.map(|(data, _)| data).ok_or_else(unasked),
            },
            Err(e) => stored.map(|(data, _)| data).ok_or(e),
        }
    }

    /// Access the underlying reqwest client
    pub fn inner(&self) -> &reqwest::blocking::Client {
        &self.inner
    }
}

/// Send `request` and return the body of a successful response; an HTTP
/// error status is an error
pub fn body_of(request: reqwest::blocking::RequestBuilder) -> Result<Vec<u8>> {
    Ok(request
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.bytes())?
        .to_vec())
}

/// Send `request` and parse the body of a successful response as JSON,
/// returned with the body. An answer that isn't the JSON expected (a
/// maintenance page with status 200, say) is an
/// [`InvalidResponse`](AppError::InvalidResponse).
pub fn fetch_json<T: DeserializeOwned>(
    request: reqwest::blocking::RequestBuilder,
) -> Result<(T, Vec<u8>)> {
    let bytes = body_of(request)?;
    Ok((parse(&bytes)?, bytes))
}

/// What the server answered to a request that may have carried an ETag
pub enum Fetched<T> {
    /// A full answer: parsed, its body, and the ETag sent with it
    New {
        data: T,
        body: Vec<u8>,
        etag: Option<String>,
    },
    /// 304: what the ETag was stored with is still the answer
    Unchanged,
}

/// Send `request`, with `etag` as `If-None-Match` when there is one, and
/// parse a full answer as JSON (see [`fetch_json`]). A 304 is
/// [`Fetched::Unchanged`].
///
/// The tag is sent back as it came, weak or strong. With the answer
/// unpacked by reqwest (gzip), the ETag header is still the server's: the
/// directory sends one tag whatever the encoding.
pub fn fetch_json_if_changed<T: DeserializeOwned>(
    request: reqwest::blocking::RequestBuilder,
    etag: Option<&str>,
) -> Result<Fetched<T>> {
    let request = match etag {
        Some(tag) => request.header(reqwest::header::IF_NONE_MATCH, tag),
        None => request,
    };
    let response = request.send()?;
    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(Fetched::Unchanged);
    }
    let response = response.error_for_status()?;
    let etag = etag_of(&response);
    let body = response.bytes()?.to_vec();
    Ok(Fetched::New {
        data: parse(&body)?,
        body,
        etag,
    })
}

/// The ETag header of `response`, if it is text
pub fn etag_of(response: &reqwest::blocking::Response) -> Option<String> {
    let tag = response.headers().get(reqwest::header::ETAG)?;
    Some(tag.to_str().ok()?.to_string())
}

fn parse<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).map_err(|e| AppError::InvalidResponse(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_client_creation() {
        let client = HttpClient::new();
        assert!(client.is_ok());
    }

    #[test]
    fn test_client_inner_access() {
        let client = HttpClient::new().unwrap();
        let _inner = client.inner();
    }

    #[test]
    fn test_get_json_invalid_url() {
        let client = HttpClient::new().unwrap();
        let result: Result<serde_json::Value> = client.get_json("http://invalid.invalid.invalid");
        assert!(result.is_err());
    }

    #[test]
    fn test_post_form_json_invalid_url() {
        let client = HttpClient::new().unwrap();
        let result: Result<serde_json::Value> =
            client.post_form_json("http://invalid.invalid.invalid", &[("key", "value")]);
        assert!(result.is_err());
    }

    /// Serve `body` once on a local port, returning the URL
    fn serve_once(body: &'static str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/json", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
        });
        url
    }

    fn temp_cache(name: &str) -> ApiCache {
        let dir = std::env::temp_dir().join(format!(
            "radiotrope-client-cache-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        ApiCache::with_dir(dir).unwrap()
    }

    /// Serve one request with `body` gzipped, if the request asks for it;
    /// returns the URL and whether it did
    fn serve_gzip_once(body: &'static str) -> (String, std::sync::mpsc::Receiver<bool>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/json", listener.local_addr().unwrap());
        let (asked_tx, asked) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let wants = request
                    .lines()
                    .any(|l| l.starts_with("accept-encoding:") && l.contains("gzip"));
                let _ = asked_tx.send(wants);
                let (encoding, bytes) = if wants {
                    let mut packed =
                        flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                    packed.write_all(body.as_bytes()).unwrap();
                    ("Content-Encoding: gzip\r\n", packed.finish().unwrap())
                } else {
                    ("", body.as_bytes().to_vec())
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{encoding}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(&bytes);
            }
        });
        (url, asked)
    }

    #[test]
    fn the_directory_is_asked_for_gzip_and_the_cache_holds_plain_json() {
        let cache = temp_cache("gzip");
        let client = HttpClient::new().unwrap().with_cache(Some(cache.clone()));
        let (url, asked) = serve_gzip_once("[1,2,3]");
        let ttl = Duration::from_secs(60);
        let first: Vec<u32> = client.get_json_cached(&url, ttl).unwrap();
        assert_eq!(first, vec![1, 2, 3]);
        assert!(asked.recv().unwrap(), "the request asks for gzip");
        // What is stored is the unpacked body: it reads back with no server
        assert_eq!(cache.get_any(&format!("GET {url}")).unwrap(), b"[1,2,3]");
        let second: Vec<u32> = client.get_json_cached(&url, ttl).unwrap();
        assert_eq!(second, first);
        let _ = std::fs::remove_dir_all(cache.dir());
    }

    /// One scripted answer of [`serve_tagged`]: status, ETag, body
    type Scripted = (u16, Option<&'static str>, &'static str);

    /// Serve one request per entry of `script`, in order. Returns the URL
    /// and, for each request served, its `If-None-Match` (None: not sent).
    fn serve_tagged(script: Vec<Scripted>) -> (String, std::sync::mpsc::Receiver<Option<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/json", listener.local_addr().unwrap());
        let (sent_tx, sent) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for (status, etag, body) in script {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let condition = request.lines().find_map(|l| {
                    let (name, value) = l.split_once(':')?;
                    name.eq_ignore_ascii_case("if-none-match")
                        .then(|| value.trim().to_string())
                });
                let _ = sent_tx.send(condition);
                let etag = etag.map(|t| format!("ETag: {t}\r\n")).unwrap_or_default();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{etag}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (url, sent)
    }

    /// Make everything in `cache` an hour old
    fn age(cache: &ApiCache) {
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        for entry in std::fs::read_dir(cache.dir()).unwrap().flatten() {
            let file = std::fs::File::options()
                .write(true)
                .open(entry.path())
                .unwrap();
            file.set_modified(old).unwrap();
        }
    }

    const MINUTE: Duration = Duration::from_secs(60);
    const WEAK: &str = "W/\"0123456789abcdef0123456789abcdef\"";

    fn ask(client: &HttpClient, url: &str) -> Result<Vec<u32>> {
        client.get_or_revalidate(&format!("GET {url}"), MINUTE, |etag| {
            fetch_json_if_changed(client.inner().get(url), etag)
        })
    }

    #[test]
    fn an_old_entry_is_asked_about_and_a_304_makes_it_fresh() {
        let cache = temp_cache("revalidate");
        let client = HttpClient::new().unwrap().with_cache(Some(cache.clone()));
        let (url, sent) = serve_tagged(vec![(200, Some(WEAK), "[1,2,3]"), (304, Some(WEAK), "")]);
        assert_eq!(ask(&client, &url).unwrap(), vec![1, 2, 3]);
        assert_eq!(sent.recv().unwrap(), None, "nothing stored, no condition");

        age(&cache);
        assert_eq!(ask(&client, &url).unwrap(), vec![1, 2, 3]);
        // The weak tag went back exactly as it came
        assert_eq!(sent.recv().unwrap().as_deref(), Some(WEAK));
        // The 304 renewed the entry: fresh for another TTL, no request
        // (the server would answer no third one)
        let key = format!("GET {url}");
        assert!(cache.get_fresh(&key, MINUTE).is_some());
        assert_eq!(ask(&client, &url).unwrap(), vec![1, 2, 3]);
        assert!(sent.try_recv().is_err());
        let _ = std::fs::remove_dir_all(cache.dir());
    }

    #[test]
    fn a_changed_answer_replaces_the_entry_and_its_tag() {
        let cache = temp_cache("changed");
        let client = HttpClient::new().unwrap().with_cache(Some(cache.clone()));
        let (url, sent) = serve_tagged(vec![
            (200, Some("\"one\""), "[1]"),
            (200, Some("\"two\""), "[2]"),
            (304, Some("\"two\""), ""),
        ]);
        assert_eq!(ask(&client, &url).unwrap(), vec![1]);
        age(&cache);
        assert_eq!(ask(&client, &url).unwrap(), vec![2]);
        age(&cache);
        assert_eq!(ask(&client, &url).unwrap(), vec![2]);
        let sent: Vec<_> = sent.iter().take(3).collect();
        assert_eq!(
            sent,
            vec![
                None,
                Some("\"one\"".to_string()),
                Some("\"two\"".to_string())
            ]
        );
        let _ = std::fs::remove_dir_all(cache.dir());
    }

    /// The directory's tags before its content-only ones carried the
    /// snapshot number (`"1837-16f032d2c5b9d339"`), and stopped matching
    /// at the next snapshot. One stored from then is sent back as it is,
    /// gets a whole answer, and gives way to the new tag.
    #[test]
    fn an_old_style_tag_costs_one_whole_answer() {
        const OLD: &str = "\"1837-16f032d2c5b9d339\"";
        let cache = temp_cache("old-tag");
        let client = HttpClient::new().unwrap().with_cache(Some(cache.clone()));
        let (url, sent) = serve_tagged(vec![
            (200, Some(OLD), "[1]"),
            (200, Some(WEAK), "[1]"),
            (304, Some(WEAK), ""),
        ]);
        assert_eq!(ask(&client, &url).unwrap(), vec![1]);
        age(&cache);
        assert_eq!(ask(&client, &url).unwrap(), vec![1]);
        age(&cache);
        assert_eq!(ask(&client, &url).unwrap(), vec![1]);
        let sent: Vec<_> = sent.iter().take(3).collect();
        assert_eq!(
            sent,
            vec![None, Some(OLD.to_string()), Some(WEAK.to_string())]
        );
        let _ = std::fs::remove_dir_all(cache.dir());
    }

    #[test]
    fn without_a_tag_that_fits_the_whole_answer_is_asked_for() {
        let cache = temp_cache("no-tag");
        let client = HttpClient::new().unwrap().with_cache(Some(cache.clone()));
        let (url, sent) = serve_tagged(vec![
            // The server sends no tag
            (200, None, "[1]"),
            (200, Some(WEAK), "[2]"),
            // An older build stored another body since: the tag isn't its
            (200, Some(WEAK), "[2]"),
            // The body file was deleted (a cleaner), the tag file wasn't
            (200, Some(WEAK), "[2]"),
            // The body no longer reads as the type asked for
            (200, Some(WEAK), "[2]"),
        ]);
        let key = format!("GET {url}");
        assert_eq!(ask(&client, &url).unwrap(), vec![1]);
        age(&cache);
        assert_eq!(ask(&client, &url).unwrap(), vec![2]);
        cache.put(&key, b"[9]");
        age(&cache);
        assert_eq!(ask(&client, &url).unwrap(), vec![2]);
        for entry in std::fs::read_dir(cache.dir()).unwrap().flatten() {
            if entry.path().extension().is_some_and(|e| e == "json") {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
        assert_eq!(ask(&client, &url).unwrap(), vec![2]);
        for entry in std::fs::read_dir(cache.dir()).unwrap().flatten() {
            if entry.path().extension().is_some_and(|e| e == "json") {
                std::fs::write(entry.path(), b"{\"not\":\"a list\"}").unwrap();
            }
        }
        age(&cache);
        assert_eq!(ask(&client, &url).unwrap(), vec![2]);
        let sent: Vec<_> = sent.iter().take(5).collect();
        assert_eq!(sent, vec![None; 5], "no request carried a condition");
        let _ = std::fs::remove_dir_all(cache.dir());
    }

    #[test]
    fn offline_or_a_304_nobody_asked_for_serves_what_is_stored() {
        let cache = temp_cache("offline-tag");
        let client = HttpClient::new().unwrap().with_cache(Some(cache.clone()));
        // A tagless answer, then a 304 all the same (a broken proxy)
        let (url, _sent) = serve_tagged(vec![(200, None, "[4]"), (304, None, "")]);
        assert_eq!(ask(&client, &url).unwrap(), vec![4]);
        age(&cache);
        assert_eq!(ask(&client, &url).unwrap(), vec![4]);
        // It did not renew the entry
        assert!(cache.get_fresh(&format!("GET {url}"), MINUTE).is_none());
        // The server is gone: the old entry still answers
        assert_eq!(ask(&client, &url).unwrap(), vec![4]);
        // With nothing stored, such a 304 is an error
        let (url, _sent) = serve_tagged(vec![(304, None, "")]);
        assert!(matches!(
            ask(&client, &url),
            Err(AppError::InvalidResponse(_))
        ));
        let _ = std::fs::remove_dir_all(cache.dir());
    }

    #[test]
    fn test_cached_get_is_served_from_cache() {
        let cache = temp_cache("hit");
        let client = HttpClient::new().unwrap().with_cache(Some(cache.clone()));
        // The server answers only once; the second call must hit the cache
        let url = serve_once("[1,2,3]");
        let ttl = Duration::from_secs(60);
        let first: Vec<u32> = client.get_json_cached(&url, ttl).unwrap();
        let second: Vec<u32> = client.get_json_cached(&url, ttl).unwrap();
        assert_eq!(first, vec![1, 2, 3]);
        assert_eq!(second, first);
        let _ = std::fs::remove_dir_all(cache.dir());
    }

    #[test]
    fn test_stale_entry_used_when_offline() {
        let cache = temp_cache("stale");
        let client = HttpClient::new().unwrap().with_cache(Some(cache.clone()));
        let url = serve_once("[7]");
        let first: Vec<u32> = client.get_json_cached(&url, Duration::ZERO).unwrap();
        // The server is gone and the entry expired, so the stale copy is used
        let second: Vec<u32> = client.get_json_cached(&url, Duration::ZERO).unwrap();
        assert_eq!(first, vec![7]);
        assert_eq!(second, vec![7]);
        let _ = std::fs::remove_dir_all(cache.dir());
    }

    #[test]
    fn test_stale_entry_used_when_the_answer_is_not_json() {
        let cache = temp_cache("garbled");
        let client = HttpClient::new().unwrap().with_cache(Some(cache.clone()));
        let url = serve_once("[7]");
        let first: Vec<u32> = client
            .get_or_fetch("k", Duration::ZERO, || fetch_json(client.inner().get(&url)))
            .unwrap();
        // A page instead of JSON, with status 200: the stale copy is used
        let url = serve_once("<html>Down for maintenance</html>");
        let second: Vec<u32> = client
            .get_or_fetch("k", Duration::ZERO, || fetch_json(client.inner().get(&url)))
            .unwrap();
        assert_eq!(first, vec![7]);
        assert_eq!(second, vec![7]);
        let _ = std::fs::remove_dir_all(cache.dir());
        // Read on its own, such an answer is an invalid response
        let url = serve_once("<html>Down for maintenance</html>");
        let e = fetch_json::<Vec<u32>>(client.inner().get(&url)).unwrap_err();
        assert!(matches!(e, AppError::InvalidResponse(_)));
    }

    #[test]
    fn test_cached_post_keys_include_params() {
        let cache = temp_cache("post");
        let client = HttpClient::new().unwrap().with_cache(Some(cache.clone()));
        let url = serve_once("[1]");
        let ttl = Duration::from_secs(60);
        let a: Vec<u32> = client
            .post_form_json_cached(&url, &[("name", "jazz")], ttl)
            .unwrap();
        assert_eq!(a, vec![1]);
        // Different params: not in the cache, and the server is gone
        let b: Result<Vec<u32>> = client.post_form_json_cached(&url, &[("name", "rock")], ttl);
        assert!(b.is_err());
        let _ = std::fs::remove_dir_all(cache.dir());
    }
}
