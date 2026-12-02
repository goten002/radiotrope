//! Shared HTTP client wrapper
//!
//! Thin wrapper around `reqwest::blocking::Client` that centralizes
//! User-Agent and timeout configuration.

use super::api_cache::ApiCache;
use crate::config::providers::API_RESPONSE_MAX_BYTES;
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
        parse(&read_body(self.inner.get(url).send()?)?)
    }

    /// POST form-encoded data and deserialize the JSON response
    pub fn post_form_json<T: DeserializeOwned>(
        &self,
        url: &str,
        params: &[(&str, &str)],
    ) -> Result<T> {
        parse(&read_body(self.inner.post(url).form(params).send()?)?)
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
        let Some(cache) = &self.cache else {
            return fetch().map(|(data, _)| data);
        };
        if let Some(data) = cache.get_fresh(key, ttl).and_then(|b| parse(&b).ok()) {
            return Ok(data);
        }
        match fetch() {
            Ok((data, bytes)) => {
                cache.put(key, &bytes);
                Ok(data)
            }
            Err(e) => cache.get_any(key).and_then(|b| parse(&b).ok()).ok_or(e),
        }
    }

    /// The response cache, if this client has one
    pub fn cache(&self) -> Option<&ApiCache> {
        self.cache.as_ref()
    }

    /// Access the underlying reqwest client
    pub fn inner(&self) -> &reqwest::blocking::Client {
        &self.inner
    }
}

/// Send `request` and return the body of a successful response; an HTTP
/// error status is an error
pub fn body_of(request: reqwest::blocking::RequestBuilder) -> Result<Vec<u8>> {
    read_body(request.send()?.error_for_status()?)
}

/// The whole body of `response`, as it is once unpacked (this client asks
/// for gzip), unless it is larger than [`API_RESPONSE_MAX_BYTES`]: then it
/// is an [`InvalidResponse`](AppError::InvalidResponse), and reading stops
/// there. Nothing the directory sends comes near that size, and a small
/// gzip body can unpack to more than there is memory.
pub fn read_body(mut response: reqwest::blocking::Response) -> Result<Vec<u8>> {
    /// Takes what is written up to `max` bytes, and fails past that
    struct Capped {
        body: Vec<u8>,
        max: usize,
        over: bool,
    }
    impl std::io::Write for Capped {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.body.len() + bytes.len() > self.max {
                self.over = true;
                return Err(std::io::Error::other("the answer is too large"));
            }
            self.body.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut capped = Capped {
        body: Vec::new(),
        max: API_RESPONSE_MAX_BYTES,
        over: false,
    };
    match response.copy_to(&mut capped) {
        Ok(_) => Ok(capped.body),
        Err(_) if capped.over => Err(AppError::InvalidResponse(format!(
            "The answer is larger than {API_RESPONSE_MAX_BYTES} bytes"
        ))),
        Err(e) => Err(e.into()),
    }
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

    /// A few KB of gzip that unpack to far more than any answer of the
    /// directory's (a hostile server or proxy): reading stops at the
    /// limit, it is an error, and nothing of it is stored
    #[test]
    fn an_answer_that_unpacks_past_the_limit_is_refused_and_not_stored() {
        use std::io::{Read, Write};
        // Valid JSON all the way, so only its size can be the reason:
        // four times the limit, in spaces before a "1"
        let mut packed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        let spaces = vec![b' '; 1024 * 1024];
        for _ in 0..4 * API_RESPONSE_MAX_BYTES / spaces.len() {
            packed.write_all(&spaces).unwrap();
        }
        packed.write_all(b"1").unwrap();
        let packed = packed.finish().unwrap();
        assert!(packed.len() < 64 * 1024, "small on the wire");

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/json", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    packed.len()
                );
                let _ = stream.write_all(&packed);
            }
        });

        let cache = temp_cache("bomb");
        let client = HttpClient::new().unwrap().with_cache(Some(cache.clone()));
        let key = format!("GET {url}");
        let cached: Result<u32> = client.get_json_cached(&url, Duration::from_secs(60));
        assert!(matches!(cached, Err(AppError::InvalidResponse(_))));
        assert!(cache.get_any(&key).is_none(), "nothing was stored");
        // Every way of reading an answer has the limit
        let plain: Result<u32> = client.get_json(&url);
        assert!(matches!(plain, Err(AppError::InvalidResponse(_))));
        let body = body_of(client.inner().get(&url));
        assert!(matches!(body, Err(AppError::InvalidResponse(_))));

        // What was stored before is still what shows
        cache.put(&key, b"7");
        let stale: u32 = client.get_json_cached(&url, Duration::ZERO).unwrap();
        assert_eq!(stale, 7);
        assert_eq!(cache.get_any(&key).unwrap(), b"7");
        let _ = std::fs::remove_dir_all(cache.dir());
    }

    /// Serve every request with its own target (path and query) as a
    /// JSON string; returns the base URL and the targets asked for
    fn serve_targets() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let target = request.split(' ').nth(1).unwrap_or("").to_string();
                let body = serde_json::to_string(&target).unwrap();
                log.lock().unwrap().push(target);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (base, seen)
    }

    /// The cache is keyed by the whole URL: a list asked for with one
    /// more parameter, another value of one, or another order of them is
    /// another entry, and never answers for its neighbour
    #[test]
    fn every_query_parameter_is_part_of_the_cache_key() {
        let cache = temp_cache("query-key");
        let client = HttpClient::new().unwrap().with_cache(Some(cache.clone()));
        let (base, seen) = serve_targets();
        let day = Duration::from_secs(24 * 3600);
        let targets = [
            "/v1/stations?limit=100",
            "/v1/stations?limit=100&near=GB",
            "/v1/stations?limit=100&near=FR",
            "/v1/stations?limit=100&near=auto",
            "/v1/stations?near=GB&limit=100",
            "/v1/stations?limit=100&near=GB&cursor=abc",
            "/v1/stations?limit=100&near=gb",
        ];
        for round in 0..2 {
            for target in targets {
                let got: String = client
                    .get_json_cached(&format!("{base}{target}"), day)
                    .unwrap();
                assert_eq!(got, target, "round {round}");
            }
        }
        // Each was asked for once, and the second round came from disk
        assert_eq!(*seen.lock().unwrap(), targets);
        let stored = std::fs::read_dir(cache.dir()).unwrap().count();
        assert_eq!(stored, targets.len());
        let _ = std::fs::remove_dir_all(cache.dir());
    }

    /// An answer of exactly the largest size is taken
    #[test]
    fn an_answer_at_the_limit_is_read_whole() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/json", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let mut body = vec![b' '; API_RESPONSE_MAX_BYTES];
                *body.last_mut().unwrap() = b'1';
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        let client = HttpClient::new().unwrap();
        let body = body_of(client.inner().get(&url)).unwrap();
        assert_eq!(body.len(), API_RESPONSE_MAX_BYTES);
        assert_eq!(parse::<u32>(&body).unwrap(), 1);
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
