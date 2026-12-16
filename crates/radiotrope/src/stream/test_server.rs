//! Minimal HTTP server for stream tests (std only, so it runs on every platform)

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// A canned response: status, extra headers and body
#[derive(Clone)]
pub struct Route {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Send a Content-Length (otherwise the body ends when the connection
    /// closes, as a live stream's does)
    pub with_length: bool,
    /// Keep the connection open after the body, sending nothing more
    pub stall: bool,
    /// Send the body again and again until the client hangs up
    pub endless: bool,
    /// Sent as the status line and headers instead of building them
    pub raw_head: Option<Vec<u8>>,
    /// Answer a `Range: bytes=first-last` request with that part of the
    /// body (206), as file servers do
    pub ranges: bool,
}

impl Route {
    pub fn new(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body: body.into(),
            with_length: true,
            stall: false,
            endless: false,
            raw_head: None,
            ranges: false,
        }
    }

    /// Serve the parts of the body that `Range` requests ask for
    pub fn with_ranges(mut self) -> Self {
        self.ranges = true;
        self
    }

    /// An empty response with this status code
    pub fn status(status: u16) -> Self {
        Self {
            status,
            ..Self::new(Vec::new())
        }
    }

    /// A 302 redirect to `location`
    pub fn redirect(location: &str) -> Self {
        Self::status(302).header("Location", location)
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// No Content-Length: the body is everything until the connection closes
    pub fn without_length(mut self) -> Self {
        self.with_length = false;
        self
    }

    /// Send `head` (the status line and headers, up to and including the
    /// blank line) as it is: an old SHOUTcast server's `ICY 200 OK`, or
    /// header bytes that aren't UTF-8
    pub fn raw_head(mut self, head: impl Into<Vec<u8>>) -> Self {
        self.raw_head = Some(head.into());
        self
    }

    /// Send the body, then nothing more for a minute without closing, as a
    /// station that stopped sending does
    pub fn stall(mut self) -> Self {
        self.stall = true;
        self
    }

    /// Send the body over and over, without a Content-Length, until the
    /// client hangs up, as a live stream does
    pub fn endless(mut self) -> Self {
        self.endless = true;
        self.without_length()
    }
}

/// Serves fixed routes on 127.0.0.1 (or another local address) until the
/// test process exits.
pub struct TestServer {
    pub base_url: String,
    routes: Arc<Mutex<HashMap<String, Route>>>,
    hits: Arc<Mutex<HashMap<String, usize>>>,
    /// The header lines of the last request for each path
    headers: Arc<Mutex<HashMap<String, Vec<String>>>>,
}

impl TestServer {
    pub fn start() -> Self {
        Self::bind("127.0.0.1:0").unwrap()
    }

    /// A server on `addr`, such as `[::1]:0` (which fails on a machine
    /// without IPv6)
    pub fn bind(addr: &str) -> std::io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let routes: Arc<Mutex<HashMap<String, Route>>> = Arc::default();
        let hits: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
        let headers: Arc<Mutex<HashMap<String, Vec<String>>>> = Arc::default();
        let routes_clone = routes.clone();
        let hits_clone = hits.clone();
        let headers_clone = headers.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let routes = routes_clone.clone();
                let hits = hits_clone.clone();
                let headers = headers_clone.clone();
                thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request_line = String::new();
                    if reader.read_line(&mut request_line).is_err() {
                        return;
                    }
                    // The remaining request headers: only `Range` is read,
                    // and all are kept for `headers`
                    let mut range: Option<(usize, usize)> = None;
                    let mut sent = Vec::new();
                    let mut line = String::new();
                    while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                        sent.push(line.trim_end().to_string());
                        if let Some(bytes) = line.to_ascii_lowercase().strip_prefix("range: bytes=")
                        {
                            range = bytes.trim().split_once('-').and_then(|(first, last)| {
                                Some((first.parse().ok()?, last.parse().ok()?))
                            });
                        }
                        line.clear();
                    }
                    let path = request_line.split_whitespace().nth(1).unwrap_or("/");
                    *hits.lock().unwrap().entry(path.to_string()).or_default() += 1;
                    headers.lock().unwrap().insert(path.to_string(), sent);
                    let mut route = routes.lock().unwrap().get(path).cloned();
                    if let (Some(route), Some((first, last))) = (route.as_mut(), range) {
                        if route.ranges && first <= last && last < route.body.len() {
                            route.status = 206;
                            route.body = route.body[first..=last].to_vec();
                        }
                    }
                    let stall = route.as_ref().is_some_and(|r| r.stall);
                    let repeat = route
                        .as_ref()
                        .filter(|r| r.endless && !r.body.is_empty())
                        .map(|r| r.body.clone());
                    let response = match route {
                        Some(Route {
                            raw_head: Some(head),
                            body,
                            ..
                        }) => [head, body].concat(),
                        Some(route) => {
                            let mut head =
                                format!("HTTP/1.1 {} X\r\nConnection: close\r\n", route.status);
                            if route.with_length {
                                head.push_str(&format!("Content-Length: {}\r\n", route.body.len()));
                            }
                            for (name, value) in &route.headers {
                                head.push_str(&format!("{name}: {value}\r\n"));
                            }
                            head.push_str("\r\n");
                            [head.into_bytes(), route.body].concat()
                        }
                        None => {
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_vec()
                        }
                    };
                    let _ = stream.write_all(&response);
                    if let Some(body) = repeat {
                        while stream.write_all(&body).is_ok() {
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                    if stall {
                        thread::sleep(Duration::from_secs(60));
                    }
                });
            }
        });
        Ok(Self {
            base_url,
            routes,
            hits,
            headers,
        })
    }

    /// The value of the header `name` in the last request for `path`
    pub fn request_header(&self, path: &str, name: &str) -> Option<String> {
        let headers = self.headers.lock().unwrap();
        headers.get(path)?.iter().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    }

    /// How many requests `path` has had
    pub fn hits(&self, path: &str) -> usize {
        self.hits.lock().unwrap().get(path).copied().unwrap_or(0)
    }

    pub fn route(&self, path: &str, route: Route) {
        self.routes.lock().unwrap().insert(path.to_string(), route);
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }
}
