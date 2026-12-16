//! The MCP server end to end: JSON-RPC lines in, JSON-RPC lines out, over an
//! in-memory pipe, for both the handshake (legacy) and the stateless
//! (2026-07-28) kind of client

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossbeam_channel::{bounded, unbounded, Receiver, Sender};
use rmcp::ServiceExt;
use serde_json::{json, Value};
use tokio::io::{
    AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
};

use radiotrope_app::data::favorites::FavoritesManager;
use radiotrope_app::data::types::{url_to_id, Favorite, Station};
use radiotrope_app::providers::{
    Category, CategoryType, ProviderRegistry, RadiotropeProvider, SearchResults, StationProvider,
};

use super::tools::RadioTools;
use super::widget;
use crate::app::state::{AppCommand, AppSnapshot};

/// A directory with two stations; searching it takes `delay`, and it
/// counts the plays reported to it
struct FakeDirectory {
    delay: Duration,
    plays: Arc<AtomicUsize>,
}

impl StationProvider for FakeDirectory {
    fn name(&self) -> &'static str {
        "Fake"
    }
    fn id(&self) -> &'static str {
        "fake"
    }
    fn search(
        &self,
        query: &str,
        limit: usize,
        _: usize,
    ) -> radiotrope_app::error::Result<SearchResults> {
        std::thread::sleep(self.delay);
        use radiotrope_app::data::types::Stream;
        let mut jazz = Station::new("Jazz FM", "http://jazz.test/stream").with_streams(vec![
            Stream::new("http://jazz.test/stream").with_audio_info(Some("MP3".into()), Some(128)),
            Stream {
                status: Some("suspect".into()),
                ..Stream::new("http://jazz.test/backup")
                    .with_audio_info(Some("AAC".into()), Some(64))
            },
        ]);
        jazz.genres = ["smooth".to_string(), "jazz".to_string()].into();
        let news = Station::new("News 24", "http://news.test/stream");
        let stations: Vec<Station> = [jazz, news]
            .into_iter()
            .filter(|s| s.name.to_lowercase().contains(&query.to_lowercase()))
            .take(limit)
            .collect();
        Ok(SearchResults {
            total: Some(stations.len()),
            stations,
            has_more: false,
        })
    }
    fn browse_categories(&self) -> radiotrope_app::error::Result<Vec<Category>> {
        Ok(vec![
            Category::new("jazz", "jazz", CategoryType::Genre).with_station_count(900),
            Category::new("pop", "pop", CategoryType::Genre).with_station_count(5000),
            Category::new("Greece", "Greece", CategoryType::Country)
                .with_station_count(700)
                .with_code(Some("GR".into())),
            Category::new("FR", "France", CategoryType::Country)
                .with_station_count(900)
                .with_code(Some("FR".into())),
            Category::new("ell", "Greek", CategoryType::Language).with_station_count(600),
            Category::new("24", "Jazz music", CategoryType::ProgrammeType).with_station_count(18),
            Category::new("1", "News", CategoryType::ProgrammeType).with_station_count(40),
        ])
    }
    fn browse_category(
        &self,
        _: &Category,
        _: usize,
        _: usize,
    ) -> radiotrope_app::error::Result<SearchResults> {
        Ok(SearchResults::empty())
    }
    fn get_popular(&self, _: usize) -> radiotrope_app::error::Result<Vec<Station>> {
        Ok(vec![])
    }
    fn get_station(&self, id: &str) -> radiotrope_app::error::Result<Option<Station>> {
        Ok((id == "jazz-id").then(|| {
            Station::new("Jazz FM", "http://jazz.test/stream")
                .with_provider("fake", Some("jazz-id".to_string()))
                .with_logo("http://jazz.test/logo.png")
                .with_metadata(
                    Some("Greece, Attica".into()),
                    Some("Greek".into()),
                    ["Jazz".to_string()].into(),
                )
        }))
    }
    fn report_click(&self, _: &Station) -> radiotrope_app::error::Result<()> {
        self.plays.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct Session {
    write: WriteHalf<DuplexStream>,
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    next_id: u64,
    commands: Receiver<AppCommand>,
    /// The window's end of the command channel
    window: Sender<AppCommand>,
    state: Arc<Mutex<AppSnapshot>>,
    favorites: Arc<Mutex<FavoritesManager>>,
    /// Plays reported to the fake directory
    plays: Arc<AtomicUsize>,
    _dir: TempDir,
}

/// A temporary folder, removed on drop
struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const MODERN: &str = "2026-07-28";

impl Session {
    async fn start(search_delay: Duration) -> Self {
        Self::with_channel(search_delay, unbounded()).await
    }

    async fn with_channel(
        search_delay: Duration,
        channel: (Sender<AppCommand>, Receiver<AppCommand>),
    ) -> Self {
        let plays = Arc::new(AtomicUsize::new(0));
        let mut providers = ProviderRegistry::new();
        providers.register(Box::new(FakeDirectory {
            delay: search_delay,
            plays: plays.clone(),
        }));
        Self::with_providers(providers, plays, channel).await
    }

    /// Over the Radiotrope directory's own client, asking the directory
    /// at `base` (see [`serve_directory`])
    async fn with_directory(base: String) -> Self {
        // A blocking HTTP client can't be built on the async thread
        let provider =
            tokio::task::spawn_blocking(move || RadiotropeProvider::with_base_url(base).unwrap())
                .await
                .unwrap();
        let mut providers = ProviderRegistry::new();
        providers.register(Box::new(provider));
        Self::with_providers(providers, Arc::default(), unbounded()).await
    }

    async fn with_providers(
        providers: ProviderRegistry,
        plays: Arc<AtomicUsize>,
        (cmd_tx, commands): (Sender<AppCommand>, Receiver<AppCommand>),
    ) -> Self {
        let state = Arc::new(Mutex::new(AppSnapshot::default()));
        let mut favs = FavoritesManager::new();
        favs.add(Favorite::new("Jazz FM", "http://jazz.test/stream"))
            .unwrap();
        let favorites = Arc::new(Mutex::new(favs));

        let dir = std::env::temp_dir().join(format!(
            "radiotrope-mcp-test-{}-{}",
            std::process::id(),
            rand_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let tools = RadioTools::new(cmd_tx.clone(), state.clone(), favorites.clone())
            .with_test_setup(providers, dir.join("favorites.json"));

        let (client, server) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move {
            if let Ok(service) = tools.serve(server).await {
                let _ = service.waiting().await;
            }
        });
        let (read, write) = tokio::io::split(client);
        Session {
            write,
            lines: BufReader::new(read).lines(),
            next_id: 0,
            commands,
            window: cmd_tx,
            state,
            favorites,
            plays,
            _dir: TempDir(dir),
        }
    }

    async fn send(&mut self, message: Value) {
        let mut line = message.to_string();
        line.push('\n');
        self.write.write_all(line.as_bytes()).await.unwrap();
    }

    async fn read(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(5), self.lines.next_line())
            .await
            .expect("no reply within 5 s")
            .unwrap()
            .expect("server closed");
        serde_json::from_str(&line).unwrap()
    }

    /// Send a request and return its reply (the whole JSON-RPC message)
    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        let reply = self.read().await;
        assert_eq!(reply["id"], id, "reply to another request: {reply}");
        reply
    }

    /// Open the way a client of 2025-11-25 or older does
    async fn legacy_handshake(&mut self, version: &str) -> Value {
        let reply = self
            .request(
                "initialize",
                json!({"protocolVersion": version, "capabilities": {},
                       "clientInfo": {"name": "test", "version": "1"}}),
            )
            .await;
        self.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        reply["result"].clone()
    }

    /// A request, in the way of a 2026-07-28 client or of an older one
    /// (after `legacy_handshake`)
    async fn ask(&mut self, modern: bool, method: &str, params: Value) -> Value {
        if modern {
            self.modern(method, params).await
        } else {
            self.request(method, params).await
        }
    }

    async fn call(&mut self, tool: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name": tool, "arguments": arguments}))
            .await["result"]
            .clone()
    }
}

fn rand_suffix() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
}

fn modern_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": MODERN,
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1"}
    })
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap_or_default()
}

#[tokio::test]
async fn a_legacy_client_gets_its_own_version_and_no_reply_to_notifications() {
    let mut s = Session::start(Duration::ZERO).await;
    let init = s.legacy_handshake("2025-06-18").await;
    assert_eq!(init["protocolVersion"], "2025-06-18");
    assert_eq!(init["serverInfo"]["name"], "radiotrope");
    assert!(init["instructions"]
        .as_str()
        .unwrap()
        .contains("get_status"));
    assert!(init["instructions"]
        .as_str()
        .unwrap()
        .contains("never change or read the player's settings"));

    // A cancel for an unknown request is a notification too: no reply, so
    // the next line read is the answer to ping
    s.send(
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                  "params": {"requestId": 99}}),
    )
    .await;
    let pong = s.request("ping", json!({})).await;
    assert!(pong.get("result").is_some());
}

#[tokio::test]
async fn a_modern_client_discovers_and_calls_without_a_handshake() {
    let mut s = Session::start(Duration::ZERO).await;
    let discover = s
        .request("server/discover", json!({"_meta": modern_meta()}))
        .await;
    let versions = discover["result"]["supportedVersions"].as_array().unwrap();
    assert!(versions.contains(&json!(MODERN)));
    assert!(versions.contains(&json!("2024-11-05")));

    let reply = s
        .request(
            "tools/call",
            json!({"name": "stop", "arguments": {}, "_meta": modern_meta()}),
        )
        .await;
    assert_eq!(reply["result"]["resultType"], "complete");
    assert!(matches!(s.commands.try_recv(), Ok(AppCommand::Stop)));
}

/// Updates are the user's to start, in the window (Help, About): no tool
/// looks for one, downloads one or restarts the player into one
#[tokio::test]
async fn no_tool_checks_for_or_installs_updates() {
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;
    let list = s.request("tools/list", json!({})).await;
    for tool in list["result"]["tools"].as_array().unwrap() {
        let name = tool["name"].as_str().unwrap();
        let text = tool.to_string().to_lowercase();
        for word in [
            "install",
            "upgrade",
            "self_update",
            "self-update",
            "check_for_update",
            "new version",
            "newer version",
            "restart to update",
        ] {
            assert!(!text.contains(word), "{name} mentions {word:?}");
        }
    }
}

#[tokio::test]
async fn every_tool_has_a_title_and_behaviour_hints() {
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;
    let list = s.request("tools/list", json!({})).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 24);
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        // The player's settings are the user's: no tool reads or changes them
        assert!(
            !name.contains("setting") && !name.contains("equalizer"),
            "{name}"
        );
        assert!(tool["title"].is_string(), "{name} has no title");
        assert!(tool["annotations"].is_object(), "{name} has no annotations");
    }
    let by_name = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap().clone();
    assert_eq!(by_name("get_status")["annotations"]["readOnlyHint"], true);
    assert_eq!(
        by_name("remove_favorite")["annotations"]["destructiveHint"],
        true
    );
    assert_eq!(
        by_name("search_stations")["annotations"]["openWorldHint"],
        true
    );
    assert!(by_name("get_status")["outputSchema"].is_object());
    assert!(by_name("search_stations")["outputSchema"].is_object());
}

#[tokio::test]
async fn an_unknown_tool_is_a_protocol_error() {
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;
    let reply = s
        .request("tools/call", json!({"name": "nope", "arguments": {}}))
        .await;
    assert_eq!(reply["error"]["code"], -32602);
}

#[tokio::test]
async fn volume_takes_numbers_as_text_but_not_nan() {
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;

    let result = s.call("set_volume", json!({"volume": "45"})).await;
    assert_eq!(text(&result), "Volume set to 45%");
    assert!(
        matches!(s.commands.try_recv(), Ok(AppCommand::SetVolume(v)) if (v - 0.45).abs() < 1e-6)
    );

    let result = s.call("set_volume", json!({"volume": "NaN"})).await;
    assert_eq!(result["isError"], true);
    assert!(s.commands.try_recv().is_err());
    assert!((s.state.lock().unwrap().volume - 0.45).abs() < 1e-6);
}

#[tokio::test]
async fn status_is_structured() {
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;
    {
        let mut st = s.state.lock().unwrap();
        st.station_name = Some("Jazz FM".into());
        st.station_url = Some("http://jazz.test/stream".into());
        st.is_resolving = true;
        st.volume = 0.3;
    }
    let result = s.call("get_status", json!({})).await;
    let status = &result["structuredContent"];
    assert_eq!(status["playback"], "resolving");
    assert_eq!(status["volume"], 30);
    assert_eq!(
        status["station"]["favorite_id"],
        url_to_id("http://jazz.test/stream")
    );
    // The same JSON as text, for clients that only read text
    let as_text: Value = serde_json::from_str(text(&result)).unwrap();
    assert_eq!(&as_text, status);
}

#[tokio::test]
async fn search_returns_details_and_marks_favorites() {
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;
    let result = s.call("search_stations", json!({"query": "jazz"})).await;
    let found = &result["structuredContent"];
    assert_eq!(found["count"], 1);
    let jazz = &found["stations"][0];
    assert_eq!(jazz["codec"], "MP3");
    assert_eq!(jazz["bitrate_kbps"], 128);
    assert_eq!(jazz["genres"], json!(["jazz", "smooth"]));
    assert_eq!(jazz["favorite_id"], url_to_id("http://jazz.test/stream"));
    // Every stream is listed, the default first
    assert_eq!(jazz["url"], "http://jazz.test/stream");
    assert_eq!(
        jazz["streams"],
        json!([
            {"url": "http://jazz.test/stream", "codec": "MP3", "bitrate_kbps": 128,
             "hls": false, "status": null},
            {"url": "http://jazz.test/backup", "codec": "AAC", "bitrate_kbps": 64,
             "hls": false, "status": "suspect"},
        ])
    );

    // Nothing given lists the most popular stations
    let result = s.call("search_stations", json!({"query": " "})).await;
    assert_eq!(result["structuredContent"]["count"], 2);
}

#[tokio::test]
async fn search_filters_combine() {
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;
    let count = |r: &Value| r["structuredContent"]["count"].as_u64().unwrap();

    let r = s.call("search_stations", json!({"genre": "jazz"})).await;
    assert_eq!(count(&r), 1);
    let r = s
        .call(
            "search_stations",
            json!({"codec": "mp3", "min_bitrate": "128"}),
        )
        .await;
    assert_eq!(count(&r), 1);
    let r = s
        .call(
            "search_stations",
            json!({"genre": "jazz", "min_bitrate": 192}),
        )
        .await;
    assert_eq!(count(&r), 0);
    let r = s.call("search_stations", json!({"sort": "sideways"})).await;
    assert_eq!(r["isError"], true, "{r}");
}

#[tokio::test]
async fn genres_countries_languages_and_programme_types_are_listed_largest_first() {
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;
    let r = s.call("list_genres", json!({})).await;
    assert_eq!(
        r["structuredContent"]["genres"],
        json!([{"name": "pop", "slug": "pop", "stations": 5000},
               {"name": "jazz", "slug": "jazz", "stations": 900}])
    );
    // The same as text, for clients that only read text
    let as_text: Value = serde_json::from_str(text(&r)).unwrap();
    assert_eq!(as_text, r["structuredContent"]);

    let r = s.call("list_countries", json!({"limit": "1"})).await;
    assert_eq!(
        r["structuredContent"]["countries"],
        json!([{"name": "France", "code": "FR", "stations": 900}])
    );
    // By a piece of the name, or by the code
    for filter in ["gree", "gr"] {
        let r = s.call("list_countries", json!({"filter": filter})).await;
        assert_eq!(
            r["structuredContent"]["countries"],
            json!([{"name": "Greece", "code": "GR", "stations": 700}]),
            "{filter}"
        );
    }

    let r = s.call("list_languages", json!({"filter": "ELL"})).await;
    assert_eq!(
        r["structuredContent"]["languages"],
        json!([{"name": "Greek", "code": "ell", "stations": 600}])
    );

    let r = s.call("list_categories", json!({})).await;
    assert_eq!(
        r["structuredContent"]["categories"],
        json!([{"name": "News", "code": "1", "stations": 40},
               {"name": "Jazz music", "code": "24", "stations": 18}])
    );
}

/// A directory on a local port, as the Radiotrope API answers: `answer`
/// gets each request's path and query and returns (status, body). Returns
/// the base URL and the requests seen.
fn serve_directory(
    answer: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            // Skip the headers
            let mut header = String::new();
            while reader.read_line(&mut header).unwrap_or(0) > 2 {
                header.clear();
            }
            let mut parts = line.split(' ');
            let method = parts.next().unwrap_or("");
            let target = parts.next().unwrap_or("").to_string();
            log.lock().unwrap().push(format!("{method} {target}"));
            let (status, body) = answer(&target);
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (base, seen)
}

const KISS_ID: &str = "st_0000000000001";

/// The directory's facets, one station (Kiss, in Greece), and nothing for
/// a search with `q=nothing`
fn small_directory(target: &str) -> (u16, String) {
    let kiss = format!(
        r#"{{"id":"{KISS_ID}","name":"Kiss","country":"GR","region":"Attica",
           "languages":["ell","eng"],"homepage":"https://kiss.example.gr",
           "category":{{"code":10,"name":"Pop music"}},
           "genres":[{{"slug":"pop","name":"Pop"}},{{"slug":"drum-and-bass","name":"Drum and Bass"}}],
           "logo":null,"streams":[{{"url":"https://stream.example.gr/kiss","codec":"aac",
           "bitrate_kbps":128,"hls":false,"status":"online"}}]}}"#
    );
    let path = target.split('?').next().unwrap_or(target);
    let body = match path {
        "/v1/genres" => r#"{"items":[{"slug":"pop","name":"Pop","stations":41},
            {"slug":"drum-and-bass","name":"Drum and Bass","stations":3}],"snapshot":1}"#
            .to_string(),
        "/v1/countries" => r#"{"items":[{"code":"GR","stations":312}],"snapshot":1}"#.to_string(),
        "/v1/languages" => r#"{"items":[{"code":"ell","stations":300}],"snapshot":1}"#.to_string(),
        "/v1/categories" => {
            r#"{"items":[{"code":10,"name":"Pop music","stations":18}],"snapshot":1}"#.to_string()
        }
        "/v1/stations" if target.contains("q=nothing") => {
            r#"{"stations":[],"total":0,"next_cursor":null,"snapshot":1}"#.to_string()
        }
        "/v1/stations" => {
            format!(r#"{{"stations":[{kiss}],"total":7,"next_cursor":"next","snapshot":1}}"#)
        }
        "/v1/stations/st_0000000000001" => kiss,
        "/v1/stations/st_0000000000001/play" => return (204, String::new()),
        _ => {
            return (
                404,
                r#"{"error":{"code":"not_found","message":"No station"}}"#.into(),
            )
        }
    };
    (200, body)
}

#[tokio::test]
async fn search_filters_reach_the_directory_by_name_or_code() {
    let (base, seen) = serve_directory(small_directory);
    let mut s = Session::with_directory(base).await;
    s.legacy_handshake("2025-11-25").await;

    // Names, as a person would say them
    let r = s
        .call(
            "search_stations",
            json!({"query": "kiss", "country": "Greece", "genre": "Drum and Bass, pop",
                   "language": "Greek", "category": "pop music", "sort": "popular",
                   "limit": 5}),
        )
        .await;
    assert_ne!(r["isError"], true, "{r}");
    let asked = seen.lock().unwrap().last().unwrap().clone();
    for part in [
        "q=kiss",
        "country=GR",
        "language=ell",
        "genre=drum-and-bass&genre=pop",
        "category=10",
        "sort=popularity",
        "limit=5",
    ] {
        assert!(asked.contains(part), "{part} not in {asked}");
    }

    // The station comes back with names, and what follow-up calls take
    let found = &r["structuredContent"];
    assert_eq!(found["count"], 1);
    assert_eq!(found["total"], 7);
    assert_eq!(found["has_more"], true);
    assert!(found["note"].is_null());
    let kiss = &found["stations"][0];
    assert_eq!(kiss["id"], KISS_ID);
    assert_eq!(kiss["name"], "Kiss");
    assert_eq!(kiss["country"], "Greece, Attica");
    assert_eq!(kiss["country_code"], "GR");
    assert_eq!(kiss["language"], "Greek, English");
    assert_eq!(kiss["genres"], json!(["Drum and Bass", "Pop"]));
    assert_eq!(kiss["codec"], "AAC");

    // Codes and slugs, and the code as a number; `order` is the old name
    // of `sort`
    s.call(
        "search_stations",
        json!({"country": "gr", "genre": "pop", "language": "ell", "category": 10,
               "order": "name"}),
    )
    .await;
    let asked = seen.lock().unwrap().last().unwrap().clone();
    for part in [
        "country=GR",
        "language=ell",
        "genre=pop",
        "category=10",
        "sort=name",
    ] {
        assert!(asked.contains(part), "{part} not in {asked}");
    }

    // The best match first is the directory's own order for a query
    s.call(
        "search_stations",
        json!({"query": "kiss", "sort": "relevance"}),
    )
    .await;
    let asked = seen.lock().unwrap().last().unwrap().clone();
    assert!(!asked.contains("sort="), "{asked}");

    // Codec and bitrate are checked page by page: no total then
    let r = s.call("search_stations", json!({"codec": "aac"})).await;
    assert_eq!(r["structuredContent"]["count"], 1);
    assert!(r["structuredContent"]["total"].is_null());
}

#[tokio::test]
async fn a_search_that_finds_nothing_says_where_the_filter_values_are() {
    let (base, seen) = serve_directory(small_directory);
    let mut s = Session::with_directory(base).await;
    s.legacy_handshake("2025-11-25").await;

    let r = s.call("search_stations", json!({"query": "nothing"})).await;
    let found = &r["structuredContent"];
    assert_eq!(found["count"], 0);
    let note = found["note"].as_str().unwrap();
    assert!(
        note.contains("list_genres") && !note.contains("  "),
        "{note}"
    );

    // A country, language or programme type the directory doesn't have
    // finds nothing, without asking for stations
    let before = seen.lock().unwrap().len();
    for filter in [
        json!({"country": "Atlantis"}),
        json!({"language": "Elvish"}),
        json!({"category": "Polka music"}),
        json!({"category": 99}),
    ] {
        let r = s.call("search_stations", filter.clone()).await;
        assert_eq!(r["structuredContent"]["count"], 0, "{filter}");
        assert!(r["structuredContent"]["note"].is_string(), "{filter}");
    }
    assert!(
        seen.lock().unwrap()[before..]
            .iter()
            .all(|asked| !asked.contains("/v1/stations")),
        "no station list was asked for"
    );
}

#[tokio::test]
async fn the_directory_lists_come_with_names_codes_and_counts() {
    let (base, _) = serve_directory(small_directory);
    let mut s = Session::with_directory(base).await;
    s.legacy_handshake("2025-11-25").await;
    for (tool, key, first) in [
        (
            "list_genres",
            "genres",
            json!({"name": "Pop", "slug": "pop", "stations": 41}),
        ),
        (
            "list_countries",
            "countries",
            json!({"name": "Greece", "code": "GR", "stations": 312}),
        ),
        (
            "list_languages",
            "languages",
            json!({"name": "Greek", "code": "ell", "stations": 300}),
        ),
        (
            "list_categories",
            "categories",
            json!({"name": "Pop music", "code": "10", "stations": 18}),
        ),
    ] {
        let r = s.call(tool, json!({})).await;
        assert_eq!(r["structuredContent"][key][0], first, "{tool}: {r}");
    }
    // A genre is found by its slug too
    let r = s
        .call("list_genres", json!({"filter": "drum-and-bass"}))
        .await;
    assert_eq!(r["structuredContent"]["genres"][0]["name"], "Drum and Bass");
}

#[tokio::test]
async fn a_station_is_looked_up_by_id_without_playing_it() {
    let (base, seen) = serve_directory(small_directory);
    let mut s = Session::with_directory(base).await;
    s.legacy_handshake("2025-11-25").await;
    s.favorites
        .lock()
        .unwrap()
        .add(Favorite::new("Kiss", "https://stream.example.gr/kiss"))
        .unwrap();

    let r = s.call("get_station", json!({"id": KISS_ID})).await;
    let kiss = &r["structuredContent"];
    assert_eq!(kiss["name"], "Kiss");
    assert_eq!(kiss["url"], "https://stream.example.gr/kiss");
    assert_eq!(kiss["country_code"], "GR");
    assert_eq!(kiss["bitrate_kbps"], 128);
    assert_eq!(
        kiss["favorite_id"],
        url_to_id("https://stream.example.gr/kiss")
    );
    assert!(s.commands.try_recv().is_err(), "nothing was played");
    assert!(
        seen.lock().unwrap().iter().all(|r| r.starts_with("GET ")),
        "and no play was reported"
    );

    for id in ["st_000000000000z", "not an id", " "] {
        let r = s.call("get_station", json!({"id": id})).await;
        assert_eq!(r["isError"], true, "{id}: {r}");
    }
    let r = s
        .call("get_station", json!({"id": "st_000000000000z"}))
        .await;
    assert!(text(&r).contains("search_stations"), "{r}");
}

#[tokio::test]
async fn an_agents_play_is_counted_only_if_the_user_allowed_it() {
    let _switch = crate::control::REPORT_PLAYS_TEST.lock().await;
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;

    // As the window starts: off until the user allows it
    crate::view_options::set_report_plays(false);
    let r = s
        .call("play_station", json!({"id": "jazz-id", "wait_seconds": 0}))
        .await;
    assert_ne!(r["isError"], true, "{r}");
    assert!(matches!(s.commands.try_recv(), Ok(AppCommand::Play { .. })));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        s.plays.load(Ordering::SeqCst),
        0,
        "no report without consent"
    );
    assert!(
        crate::app::controller::play_report::play_to_report(
            "http://jazz.test/stream",
            crate::view_options::report_plays(),
            &s.favorites.lock().unwrap(),
        )
        .is_none(),
        "nor once it plays"
    );

    // No tool takes it as an argument, and one slipped in changes nothing
    let list = s.request("tools/list", json!({})).await;
    for tool in list["result"]["tools"].as_array().unwrap() {
        let input = tool["inputSchema"].to_string().to_lowercase();
        assert!(
            !input.contains("report") && !input.contains("consent"),
            "{} takes it",
            tool["name"]
        );
    }
    for (tool, mut args) in [
        ("get_status", json!({})),
        ("set_volume", json!({"volume": 50})),
        ("play_station", json!({"id": "jazz-id", "wait_seconds": 0})),
    ] {
        args["report_plays"] = json!(true);
        args["allowed"] = json!(true);
        s.call(tool, args).await;
    }
    assert!(
        !crate::view_options::report_plays(),
        "still the user's choice"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(s.plays.load(Ordering::SeqCst), 0);

    // The user allows it in the window. The play is counted by the
    // controller once the station plays (app::controller::play_report,
    // whose tests count it once), not by the tool as well
    crate::view_options::set_report_plays(true);
    s.call("play_station", json!({"id": "jazz-id", "wait_seconds": 0}))
        .await;
    // Looking a station up is not a play
    s.call("get_station", json!({"id": "jazz-id"})).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        s.plays.load(Ordering::SeqCst),
        0,
        "the controller counts it"
    );

    crate::view_options::set_report_plays(false);
}

#[tokio::test]
async fn favorites_are_found_by_text_and_put_in_a_new_order() {
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;
    {
        let mut favs = s.favorites.lock().unwrap();
        favs.add(Favorite::from_station(
            Station::new("News 24", "http://news.test/stream").with_metadata(
                Some("Greece".into()),
                None,
                Default::default(),
            ),
        ))
        .unwrap();
        favs.add(Favorite::from_station(
            Station::new("Rock FM", "http://rock.test/stream").with_metadata(
                None,
                None,
                ["Classic Rock".to_string()].into(),
            ),
        ))
        .unwrap();
    }
    let names = |r: &Value| -> Vec<String> {
        r["structuredContent"]["favorites"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["name"].as_str().unwrap().to_string())
            .collect()
    };
    let all = s.call("list_favorites", json!({})).await;
    assert_eq!(names(&all), ["Jazz FM", "News 24", "Rock FM"]);
    // By name, country or genre
    for (query, found) in [
        ("JAZZ", "Jazz FM"),
        ("greece", "News 24"),
        ("classic", "Rock FM"),
    ] {
        let r = s.call("list_favorites", json!({"query": query})).await;
        assert_eq!(names(&r), [found], "{query}");
    }
    let none = s.call("list_favorites", json!({"query": "polka"})).await;
    assert!(names(&none).is_empty());

    // The ones given come first; the rest keep their order
    let rock = url_to_id("http://rock.test/stream");
    let r = s.call("reorder_favorites", json!({"ids": [rock]})).await;
    assert_eq!(text(&r), "Moved 1 favorite to the top");
    let all = s.call("list_favorites", json!({})).await;
    assert_eq!(names(&all), ["Rock FM", "Jazz FM", "News 24"]);
    let news = url_to_id("http://news.test/stream");
    let jazz = url_to_id("http://jazz.test/stream");
    s.call("reorder_favorites", json!({"ids": [news, jazz, rock]}))
        .await;
    let all = s.call("list_favorites", json!({})).await;
    assert_eq!(names(&all), ["News 24", "Jazz FM", "Rock FM"]);

    // An unknown id changes nothing and says where ids come from
    let r = s
        .call("reorder_favorites", json!({"ids": [rock, "nope"]}))
        .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(text(&r).contains("list_favorites"), "{r}");
    let r = s.call("reorder_favorites", json!({"ids": []})).await;
    assert_eq!(r["isError"], true, "{r}");
    let all = s.call("list_favorites", json!({})).await;
    assert_eq!(names(&all), ["News 24", "Jazz FM", "Rock FM"]);
}

#[tokio::test]
async fn a_slow_search_does_not_hold_up_other_calls() {
    let mut s = Session::start(Duration::from_millis(800)).await;
    s.legacy_handshake("2025-11-25").await;
    s.send(json!({"jsonrpc": "2.0", "id": 100, "method": "tools/call",
                  "params": {"name": "search_stations", "arguments": {"query": "news"}}}))
        .await;
    s.send(json!({"jsonrpc": "2.0", "id": 101, "method": "ping"}))
        .await;
    assert_eq!(
        s.read().await["id"],
        101,
        "ping must not wait for the search"
    );
    assert_eq!(s.read().await["id"], 100);
}

#[tokio::test]
async fn adding_the_playing_url_keeps_the_station_and_refuses_a_second_default() {
    use radiotrope_app::data::types::Stream;
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;
    let a = "http://news.test/a";
    let b = "http://news.test/b";
    let mut station = Station::new("News", a)
        .with_provider("radiotrope", Some("news-id".into()))
        .with_streams(vec![
            Stream::new(a),
            Stream::new(b).with_audio_info(Some("AAC".into()), Some(96)),
        ]);
    for url in [a, b] {
        station.set_default(url);
        {
            let mut state = s.state.lock().unwrap();
            state.station_url = Some(url.into());
            state.station = Some(Arc::new(station.clone()));
        }
        let result = s
            .call("add_favorite", json!({"url":url, "name":"My News"}))
            .await;
        assert_eq!(result["isError"] == true, url == b);
    }
    let favorites = s.favorites.lock().unwrap();
    assert!(favorites.get_by_url(b).is_none());
    let saved = &favorites.get_by_url(a).unwrap().station;
    assert_eq!(saved.name, "My News");
    assert_eq!(saved.streams, station.streams);
    assert_eq!(saved.provider_id, station.provider_id);
}

// The status gives the address of the stream that plays: adding that one
// while a backup plays saves the station, not the backup alone
#[tokio::test]
async fn adding_the_backup_that_plays_saves_the_station_under_its_default() {
    use radiotrope_app::data::types::{url_to_id, Stream};
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;
    let a = "http://news.test/a";
    let b = "http://news.test/b";
    let station = Station::new("News", a)
        .with_provider("radiotrope", Some("news-id".into()))
        .with_streams(vec![Stream::new(a), Stream::new(b)]);
    {
        let mut state = s.state.lock().unwrap();
        state.station_url = Some(a.into());
        state.stream_url = Some(b.into());
        state.station = Some(Arc::new(station.clone()));
    }
    let result = s
        .call("add_favorite", json!({"url":b, "name":"News"}))
        .await;
    assert!(result["isError"] != true, "{result}");
    assert!(result.to_string().contains(&url_to_id(a)), "{result}");
    {
        let favorites = s.favorites.lock().unwrap();
        assert!(favorites.get_by_url(b).is_none());
        assert_eq!(favorites.get_by_url(a).unwrap().station, station);
    }
    // A backup that isn't the one playing is an address like any other
    s.favorites.lock().unwrap().remove_by_url(a).unwrap();
    s.state.lock().unwrap().stream_url = Some(a.into());
    s.call("add_favorite", json!({"url":b, "name":"Other"}))
        .await;
    let favorites = s.favorites.lock().unwrap();
    assert_eq!(favorites.get_by_url(b).unwrap().station.streams.len(), 1);
}

#[tokio::test]
async fn favorites_can_be_added_listed_played_and_removed() {
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;

    let added = s
        .call(
            "add_favorite",
            json!({"url": "http://news.test/stream", "name": "News 24"}),
        )
        .await;
    assert!(text(&added).contains(&url_to_id("http://news.test/stream")));

    let list = s.call("list_favorites", json!({})).await;
    let names: Vec<&str> = list["structuredContent"]["favorites"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&"News 24"));

    let id = url_to_id("http://news.test/stream");
    s.call("play_favorite", json!({"id": id, "wait_seconds": 0}))
        .await;
    assert!(matches!(
        s.commands.try_recv(),
        Ok(AppCommand::Play { url, .. }) if url == "http://news.test/stream"
    ));

    let missing = s.call("play_favorite", json!({"id": "nope"})).await;
    assert_eq!(missing["isError"], true);

    s.call("remove_favorite", json!({"id": id})).await;
    assert!(!s
        .favorites
        .lock()
        .unwrap()
        .is_favorite("http://news.test/stream"));
    let by_url = s
        .call("remove_favorite", json!({"url": "http://jazz.test/stream"}))
        .await;
    assert_eq!(text(&by_url), "Removed \"Jazz FM\" from favorites");
    assert!(s.favorites.lock().unwrap().is_empty());
}

/// Plays like the controller: resolving, then playing a moment later, or
/// failing for a URL with "broken" in it
fn fake_controller(commands: Receiver<AppCommand>, state: Arc<Mutex<AppSnapshot>>) {
    std::thread::spawn(move || {
        while let Ok(cmd) = commands.recv() {
            let AppCommand::Play {
                url,
                name,
                logo_url,
                country,
                taken,
                ..
            } = cmd
            else {
                continue;
            };
            {
                let mut st = state.lock().unwrap();
                st.play_seq += 1;
                st.station_url = Some(url.clone());
                st.station_name = name;
                st.station_logo_url = logo_url;
                st.station_country = country;
                st.is_resolving = true;
                st.last_error = None;
                st.playback = radiotrope::audio::PlaybackState::Stopped;
                if let Some(taken) = taken {
                    let _ = taken.send(st.play_seq);
                }
            }
            std::thread::sleep(Duration::from_millis(150));
            let mut st = state.lock().unwrap();
            st.is_resolving = false;
            if url.contains("broken") {
                st.last_error = Some("HTTP 404".into());
            } else {
                st.playback = radiotrope::audio::PlaybackState::Playing;
                st.codec_name = "MP3".into();
                st.bitrate = Some(128);
            }
        }
    });
}

#[tokio::test]
async fn a_favorite_lists_its_streams_and_plays_its_default_with_the_others_as_backups() {
    use radiotrope_app::data::types::{Favorite, Stream};
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;
    {
        let mut station = Station::new("Three FM", "http://three.test/a").with_streams(vec![
            Stream::new("http://three.test/a"),
            Stream::new("http://three.test/b").with_audio_info(Some("MP3".into()), Some(96)),
            Stream::new("http://three.test/c"),
        ]);
        // The user picked the second as the default
        station.set_default("http://three.test/b");
        let mut favorites = s.favorites.lock().unwrap();
        favorites.add(Favorite::from_station(station)).unwrap();
    }

    let list = s.call("list_favorites", json!({})).await;
    let three = list["structuredContent"]["favorites"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "Three FM")
        .cloned()
        .unwrap();
    assert_eq!(three["url"], "http://three.test/b");
    let urls: Vec<&str> = three["streams"]
        .as_array()
        .unwrap()
        .iter()
        .map(|stream| stream["url"].as_str().unwrap())
        .collect();
    assert_eq!(
        urls,
        [
            "http://three.test/a",
            "http://three.test/b",
            "http://three.test/c"
        ]
    );
    assert_eq!(three["streams"][1]["bitrate_kbps"], 96);

    let id = url_to_id("http://three.test/b");
    s.call("play_favorite", json!({"id": id, "wait_seconds": 0}))
        .await;
    let Ok(AppCommand::Play { url, backups, .. }) = s.commands.try_recv() else {
        panic!("the favorite must be played");
    };
    assert_eq!(url, "http://three.test/b");
    assert_eq!(backups, ["http://three.test/a", "http://three.test/c"]);

    // A directory station plays its first stream, the others standing by
    s.call("play_station", json!({"id": "jazz-id", "wait_seconds": 0}))
        .await;
    let Ok(AppCommand::Play { url, backups, .. }) = s.commands.try_recv() else {
        panic!("the station must be played");
    };
    assert_eq!(url, "http://jazz.test/stream");
    assert!(backups.is_empty(), "this one has a single stream");
}

#[tokio::test]
async fn play_waits_for_the_outcome() {
    let mut s = Session::start(Duration::ZERO).await;
    fake_controller(s.commands.clone(), s.state.clone());
    s.legacy_handshake("2025-11-25").await;

    let played = s
        .call(
            "play_url",
            json!({"url": "http://jazz.test/stream", "name": "Jazz FM"}),
        )
        .await;
    assert_eq!(text(&played), "Playing Jazz FM (MP3, 128 kbps)");

    let failed = s
        .call("play_url", json!({"url": "http://broken.test/stream"}))
        .await;
    assert_eq!(failed["isError"], true);
    assert!(text(&failed).contains("HTTP 404"), "{failed}");

    let by_id = s.call("play_station", json!({"id": "jazz-id"})).await;
    assert!(text(&by_id).starts_with("Playing Jazz FM"), "{by_id}");
    // The logo and country go with it, for the header
    let state = s.state.lock().unwrap().clone();
    assert_eq!(
        state.station_logo_url.as_deref(),
        Some("http://jazz.test/logo.png")
    );
    assert_eq!(state.station_country.as_deref(), Some("Greece, Attica"));
    let unknown = s.call("play_station", json!({"id": "nope"})).await;
    assert_eq!(unknown["isError"], true);
}

#[tokio::test]
async fn play_reports_its_own_station_not_one_started_just_before() {
    let mut s = Session::start(Duration::ZERO).await;
    fake_controller(s.commands.clone(), s.state.clone());
    s.legacy_handshake("2025-11-25").await;
    // The window starts a station that fails, just before the agent's
    s.window
        .send(AppCommand::Play {
            url: "http://broken.test/stream".into(),
            station: None,
            backups: Vec::new(),
            name: None,
            logo_url: None,
            country: None,
            taken: None,
        })
        .unwrap();
    let played = s
        .call(
            "play_url",
            json!({"url": "http://jazz.test/stream", "name": "Jazz FM"}),
        )
        .await;
    assert_eq!(text(&played), "Playing Jazz FM (MP3, 128 kbps)", "{played}");
}

#[tokio::test]
async fn a_busy_player_says_so_at_once() {
    // A queue with no room: the controller is stuck
    let (tx, rx) = bounded(1);
    tx.send(AppCommand::Stop).unwrap();
    let mut s = Session::with_channel(Duration::ZERO, (tx, rx)).await;
    s.legacy_handshake("2025-11-25").await;
    let started = std::time::Instant::now();
    for (tool, args) in [
        ("stop", json!({})),
        ("set_muted", json!({"muted": true})),
        ("play_url", json!({"url": "http://jazz.test/stream"})),
    ] {
        let r = s.call(tool, args).await;
        assert_eq!(r["isError"], true, "{tool}: {r}");
        assert!(text(&r).contains("busy"), "{tool}: {r}");
    }
    assert!(started.elapsed() < Duration::from_secs(2));
    // Nothing went in behind the Stop
    assert_eq!(s.commands.len(), 1);
}

#[tokio::test]
async fn add_favorite_refuses_overlong_text_and_too_many_favorites() {
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;
    let long_name = "n".repeat(513);
    let r = s
        .call(
            "add_favorite",
            json!({"url": "http://long.test/stream", "name": long_name}),
        )
        .await;
    assert_eq!(r["isError"], true, "{r}");
    let long_url = format!("http://long.test/{}", "x".repeat(2048));
    let r = s
        .call("add_favorite", json!({"url": long_url, "name": "Long"}))
        .await;
    assert_eq!(r["isError"], true, "{r}");
    // Counted in characters: 512 Greek letters (1024 bytes) are fine
    let greek = "α".repeat(512);
    let r = s
        .call(
            "add_favorite",
            json!({"url": "http://greek.test/stream", "name": greek}),
        )
        .await;
    assert_ne!(r["isError"], true, "{r}");

    {
        let mut favs = s.favorites.lock().unwrap();
        for i in favs.count()..1000 {
            favs.add(Favorite::new("Filler", format!("http://filler.test/{i}")))
                .unwrap();
        }
    }
    let r = s
        .call(
            "add_favorite",
            json!({"url": "http://one-more.test/stream", "name": "One more"}),
        )
        .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(text(&r).contains("1000"), "{r}");
    assert_eq!(s.favorites.lock().unwrap().count(), 1000);
}

#[tokio::test]
async fn an_agent_records_with_the_settings_the_window_has() {
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;
    {
        let mut st = s.state.lock().unwrap();
        st.playback = radiotrope::audio::PlaybackState::Playing;
        st.eq_enabled = true;
        st.recording_setup = crate::app::state::RecordingSetup {
            dir: Some(std::env::temp_dir().join("rt-rec-test")),
            format: radiotrope::audio::RecordingFormat::Opus,
            bitrate: Some(96),
            with_eq: true,
        };
    }
    // Nothing answers the command here: the tool says it is starting
    let r = s.call("start_recording", json!({})).await;
    assert_ne!(r["isError"], true, "{r}");
    match s.commands.try_recv() {
        Ok(AppCommand::StartRecording {
            folder,
            format,
            bitrate,
            with_eq,
            ..
        }) => {
            assert_eq!(folder, std::env::temp_dir().join("rt-rec-test"));
            assert_eq!(format, radiotrope::audio::RecordingFormat::Opus);
            assert_eq!(bitrate, Some(96));
            assert!(with_eq);
        }
        _ => panic!("no StartRecording"),
    }
}

#[tokio::test]
async fn status_names_the_agent_that_changed_the_player() {
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;
    let status = s.call("get_status", json!({})).await;
    assert!(status["structuredContent"]["last_agent_change"].is_null());

    s.call("set_muted", json!({"muted": true})).await;
    assert!(matches!(s.commands.try_recv(), Ok(AppCommand::Mute)));
    let status = s.call("get_status", json!({})).await;
    let change = &status["structuredContent"]["last_agent_change"];
    assert_eq!(change["by"], "test");
    assert_eq!(change["action"], "mute");

    // A 2026-07-28 client names itself on the request
    let mut meta = modern_meta();
    meta["io.modelcontextprotocol/clientInfo"]["name"] = json!("other-agent");
    let mut m = Session::start(Duration::ZERO).await;
    m.request(
        "tools/call",
        json!({"name": "stop", "arguments": {}, "_meta": meta.clone()}),
    )
    .await;
    let status = m
        .request(
            "tools/call",
            json!({"name": "get_status", "arguments": {}, "_meta": meta}),
        )
        .await;
    assert_eq!(
        status["result"]["structuredContent"]["last_agent_change"]["by"],
        "other-agent"
    );
}

#[tokio::test]
async fn recording_needs_a_station_playing() {
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;
    let r = s.call("start_recording", json!({})).await;
    assert_eq!(r["isError"], true);
    let r = s.call("stop_recording", json!({})).await;
    assert_eq!(text(&r), "Not recording");
    assert!(s.commands.try_recv().is_err());
}

/// Answers schedule changes as the player does, keeping the entries in the
/// shared state; refuses a second recording
fn fake_scheduler(commands: Receiver<AppCommand>, state: Arc<Mutex<AppSnapshot>>) {
    use radiotrope_app::data::schedule::Action;
    std::thread::spawn(move || {
        while let Ok(cmd) = commands.recv() {
            let mut st = state.lock().unwrap();
            match cmd {
                AppCommand::SaveScheduleEntry { mut entry, reply } => {
                    let result = if entry.action == Action::Record
                        && st.schedule.iter().any(|e| e.action == Action::Record)
                    {
                        Err("Overlaps Record Jazz FM".to_string())
                    } else {
                        entry.id = st.schedule.len() as u64 + 1;
                        st.schedule.push(entry.clone());
                        Ok(entry.id)
                    };
                    let _ = reply.unwrap().send(result);
                }
                AppCommand::RemoveScheduleEntry { id, reply } => {
                    st.schedule.retain(|e| e.id != id);
                    let _ = reply.unwrap().send(Ok(()));
                }
                AppCommand::SetScheduleEntryEnabled { id, enabled, reply } => {
                    if let Some(e) = st.schedule.iter_mut().find(|e| e.id == id) {
                        e.enabled = enabled;
                    }
                    let _ = reply.unwrap().send(Ok(()));
                }
                _ => {}
            }
        }
    });
}

#[tokio::test]
async fn an_agent_schedules_a_recording_of_a_favorite() {
    let mut s = Session::start(Duration::ZERO).await;
    s.favorites
        .lock()
        .unwrap()
        .add(Favorite::from_station(
            Station::new("Rock FM", "http://rock.test/stream").with_logo("http://rock.test/l.png"),
        ))
        .unwrap();
    fake_scheduler(s.commands.clone(), s.state.clone());
    s.legacy_handshake("2025-11-25").await;

    let added = s
        .call(
            "add_schedule_entry",
            json!({"action": "record", "favorite_id": url_to_id("http://rock.test/stream"),
                   "start": "20:00", "end_at": "22:00", "days": ["sat"]}),
        )
        .await;
    assert_eq!(added["isError"], false, "{added}");
    assert!(
        text(&added).starts_with("Scheduled Record Rock FM at 20:00 (Saturdays · until 22:00)"),
        "{added}"
    );
    {
        let st = s.state.lock().unwrap();
        let entry = &st.schedule[0];
        let station = entry.station.as_ref().unwrap();
        assert_eq!(station.logo_url.as_deref(), Some("http://rock.test/l.png"));
    }

    // A second one at the same time is refused with the player's reason
    let again = s
        .call(
            "add_schedule_entry",
            json!({"action": "record", "url": "http://news.test/stream", "start": "20:30",
                   "end_after_minutes": "60", "days": ["weekends"]}),
        )
        .await;
    assert_eq!(again["isError"], true, "{again}");
    assert_eq!(text(&again), "Overlaps Record Jazz FM");

    let list = s.call("list_schedule", json!({})).await;
    let entries = list["structuredContent"]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["days"], json!(["sat"]));
    assert_eq!(entries[0]["action"], "record");
    assert!(entries[0]["next"].is_string());

    let off = s
        .call(
            "set_schedule_entry_enabled",
            json!({"id": 1, "enabled": false}),
        )
        .await;
    assert_eq!(text(&off), "Switched off: Record Rock FM");
    let removed = s.call("remove_schedule_entry", json!({"id": "1"})).await;
    assert_eq!(text(&removed), "Removed Record Rock FM from the schedule");
    let gone = s.call("remove_schedule_entry", json!({"id": 1})).await;
    assert_eq!(gone["isError"], true);
}

#[tokio::test]
async fn schedule_arguments_are_checked_before_the_player_hears_of_them() {
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;
    for (args, error) in [
        (
            json!({"action": "play", "start": "25:00", "url": "http://a.test/s"}),
            "start must be",
        ),
        (
            json!({"action": "play", "start": "07:00"}),
            "Give the station",
        ),
        (
            json!({"action": "play", "start": "07:00", "url": "ftp://a"}),
            "url must start",
        ),
        (
            json!({"action": "play", "start": "07:00", "url": "http://a.test/s", "days": ["funday"]}),
            "Not a day",
        ),
        (
            json!({"action": "play", "start": "07:00", "url": "http://a.test/s", "volume": 150}),
            "volume must be",
        ),
        (
            json!({"action": "record", "start": "07:00", "url": "http://a.test/s", "end_at": "08:00", "end_after_minutes": 5}),
            "Give end_after_minutes or end_at",
        ),
    ] {
        let r = s.call("add_schedule_entry", args).await;
        assert_eq!(r["isError"], true, "{r}");
        assert!(text(&r).starts_with(error), "{r}");
    }
    assert!(s.commands.try_recv().is_err(), "nothing reached the player");
}

#[tokio::test]
async fn the_sleep_timer_tool_sets_and_clears_it() {
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;
    let set = s.call("set_sleep_timer", json!({"minutes": 45})).await;
    assert!(text(&set).starts_with("Playback stops in 45 min"), "{set}");
    assert!(matches!(
        s.commands.try_recv(),
        Ok(AppCommand::SetSleepTimer {
            minutes: Some(45),
            fade: true
        })
    ));
    let off = s.call("set_sleep_timer", json!({"minutes": 0})).await;
    assert_eq!(text(&off), "Sleep timer off");
    assert!(matches!(
        s.commands.try_recv(),
        Ok(AppCommand::SetSleepTimer { minutes: None, .. })
    ));
    let bad = s.call("set_sleep_timer", json!({"minutes": 5000})).await;
    assert_eq!(bad["isError"], true);
}

// ---------------------------------------------------------------------------
// MCP 2026-07-28 ("MCP 2") on the wire
//
// rmcp gives these answers; the tests hold it to them, so an rmcp update that
// changes one is caught here. The same checks over HTTP are in network.rs.
// ---------------------------------------------------------------------------

/// Every protocol version the server speaks: four with the handshake, and
/// the stateless one
const VERSIONS: [&str; 5] = [
    "2024-11-05",
    "2025-03-26",
    "2025-06-18",
    "2025-11-25",
    MODERN,
];

impl Session {
    /// The next message, or `None` if the server says nothing for `within`
    async fn read_within(&mut self, within: Duration) -> Option<Value> {
        match tokio::time::timeout(within, self.lines.next_line()).await {
            Ok(line) => Some(serde_json::from_str(&line.unwrap().expect("server closed")).unwrap()),
            Err(_) => None,
        }
    }

    /// A request the way a 2026-07-28 client sends it: no handshake before
    /// it, its version and name inside it
    async fn modern(&mut self, method: &str, mut params: Value) -> Value {
        params["_meta"] = modern_meta();
        self.request(method, params).await
    }
}

fn tool_names(list: &Value) -> Vec<&str> {
    list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_modern_client_gets_the_versions_the_tools_in_order_and_cache_hints() {
    let mut s = Session::start(Duration::ZERO).await;
    let discover = s.modern("server/discover", json!({})).await;
    let result = &discover["result"];
    assert_eq!(result["supportedVersions"], json!(VERSIONS));
    assert_eq!(result["resultType"], "complete");
    assert_eq!(
        result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "radiotrope"
    );
    assert!(result["instructions"]
        .as_str()
        .unwrap()
        .contains("never change or read the player's settings"));
    // Both hints are required on discover and on lists
    // Neither changes while the player runs: good for five minutes
    assert_eq!(result["ttlMs"], 300_000, "{result}");
    assert!(result["cacheScope"].is_string(), "{result}");

    let list = s.modern("tools/list", json!({})).await;
    let names = tool_names(&list);
    assert_eq!(names.len(), 24);
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted, "tools are listed in a fixed order");
    assert_eq!(list["result"]["resultType"], "complete");
    assert_eq!(list["result"]["ttlMs"], 300_000, "{list}");
    // The list holds nothing personal: any client may keep it
    assert_eq!(list["result"]["cacheScope"], "public");

    let status = s
        .modern("tools/call", json!({"name": "get_status", "arguments": {}}))
        .await;
    assert_eq!(status["result"]["resultType"], "complete");
    assert_eq!(status["result"]["structuredContent"]["playback"], "stopped");
}

#[tokio::test]
async fn a_modern_connection_outlives_notifications_and_methods_it_does_not_have() {
    let mut s = Session::start(Duration::ZERO).await;
    s.modern("server/discover", json!({})).await;
    s.modern("tools/list", json!({})).await;
    // A notification gets no reply and ends nothing. (It needs a request
    // other than discover before it: until one has come, rmcp 3.12 hasn't
    // settled which kind of client this is and closes the connection on a
    // notification, rust-sdk issue #1505. No notification of 2026-07-28
    // has a reason to come that early.)
    s.send(
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                  "params": {"requestId": 99, "_meta": modern_meta()}}),
    )
    .await;
    let stop = s
        .modern("tools/call", json!({"name": "stop", "arguments": {}}))
        .await;
    assert_eq!(stop["result"]["isError"], false, "{stop}");

    // Gone from the protocol (ping, logging), or never ours (prompts,
    // subscriptions): not found, and the connection carries on
    for (method, params) in [
        ("ping", json!({})),
        ("logging/setLevel", json!({"level": "debug"})),
        ("prompts/list", json!({})),
        (
            "subscriptions/listen",
            json!({"notifications": {"toolsListChanged": true}}),
        ),
    ] {
        let reply = s.modern(method, params).await;
        assert_eq!(reply["error"]["code"], -32601, "{method}: {reply}");
    }
    let again = s.modern("server/discover", json!({})).await;
    assert!(again["result"]["supportedVersions"].is_array(), "{again}");
}

#[tokio::test]
async fn a_version_we_do_not_speak_is_refused_with_the_ones_we_do() {
    let mut s = Session::start(Duration::ZERO).await;
    let mut meta = modern_meta();
    meta["io.modelcontextprotocol/protocolVersion"] = json!("1900-01-01");
    let refused = s.request("tools/list", json!({"_meta": meta})).await;
    assert_eq!(refused["error"]["code"], -32022, "{refused}");
    assert_eq!(refused["error"]["data"]["requested"], "1900-01-01");
    assert_eq!(refused["error"]["data"]["supported"], json!(VERSIONS));
    // The client picks one from the list and goes on
    let list = s.modern("tools/list", json!({})).await;
    assert_eq!(tool_names(&list).len(), 24);
}

#[tokio::test]
async fn a_request_with_neither_a_handshake_nor_its_version_is_refused() {
    let mut s = Session::start(Duration::ZERO).await;
    let refused = s.request("tools/list", json!({})).await;
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("protocolVersion"),
        "{refused}"
    );
}

/// What a client that speaks both does with an old server: it tries
/// `server/discover`, then opens with the handshake. Ours must allow that
/// order too.
#[tokio::test]
async fn a_client_that_discovered_can_still_open_with_the_handshake() {
    let mut s = Session::start(Duration::ZERO).await;
    s.modern("server/discover", json!({})).await;
    let init = s.legacy_handshake("2025-11-25").await;
    assert_eq!(init["protocolVersion"], "2025-11-25");
    let list = s.request("tools/list", json!({})).await;
    assert_eq!(tool_names(&list).len(), 24);

    // The handshake can't pick the stateless version: it gets the newest
    // one that has a handshake
    let mut s = Session::start(Duration::ZERO).await;
    let init = s.legacy_handshake(MODERN).await;
    assert_eq!(init["protocolVersion"], "2025-11-25");
}

/// VS Code and Gemini CLI still open with the handshake: every older
/// version keeps working, in the shape it always had
#[tokio::test]
async fn every_older_version_keeps_its_handshake_and_its_plain_answers() {
    for version in &VERSIONS[..4] {
        let mut s = Session::start(Duration::ZERO).await;
        let init = s.legacy_handshake(version).await;
        assert_eq!(init["protocolVersion"], *version);
        assert_allowed_capabilities(&init["capabilities"]);

        let list = s.request("tools/list", json!({})).await;
        assert_eq!(tool_names(&list).len(), 24, "{version}");
        // Nothing of 2026-07-28 goes to a client that doesn't know it
        for field in ["resultType", "ttlMs", "cacheScope"] {
            assert!(list["result"].get(field).is_none(), "{version}: {field}");
        }
        let status = s.call("get_status", json!({})).await;
        assert!(status.get("resultType").is_none(), "{version}: {status}");
        assert_eq!(status["structuredContent"]["playback"], "stopped");
        let pong = s.request("ping", json!({})).await;
        assert_eq!(pong["result"], json!({}), "{version}");
    }
}

/// The one extension the settings rule allows: an MCP Apps widget
const UI_EXTENSION: &str = "io.modelcontextprotocol/ui";

/// The capabilities the settings rule allows (see `get_info` in server.rs):
/// tools; and, for an MCP Apps widget only, resources and the UI extension
pub(super) fn assert_allowed_capabilities(capabilities: &Value) {
    let capabilities = capabilities.as_object().expect("capabilities");
    assert!(capabilities.contains_key("tools"), "{capabilities:?}");
    for (name, value) in capabilities {
        match name.as_str() {
            "tools" => {}
            // Read-only: nothing to subscribe to, so no setting can be
            // watched either
            "resources" => assert_ne!(value["subscribe"], true, "{value}"),
            "extensions" => {
                for extension in value.as_object().expect("extensions").keys() {
                    assert_eq!(extension, UI_EXTENSION, "only the widget's extension");
                }
            }
            other => panic!("the server must not offer {other:?}: see the rule in server.rs"),
        }
    }
}

/// Words that would name a setting or the consent in a tool's or a
/// resource's name
const SETTINGS_WORDS: [&str; 7] = [
    "setting",
    "config",
    "preference",
    "equalizer",
    "filter",
    "consent",
    "play_count",
];

/// The settings rule, on the wire (see `get_info` in server.rs): the server
/// offers tools and, at most, an MCP Apps widget. No elicitation, no
/// sampling, no prompts or subscriptions, and no tool or resource that reads
/// or changes a setting or touches the Report Play Count consent.
///
/// If this fails after a change, don't loosen it before reading the rule:
/// the player's settings and that consent are the user's, given in the
/// window, never through an agent.
#[tokio::test]
async fn the_server_offers_tools_and_at_most_a_widget() {
    let mut s = Session::start(Duration::ZERO).await;
    let discover = s.modern("server/discover", json!({})).await;
    assert_allowed_capabilities(&discover["result"]["capabilities"]);

    let list = s.modern("tools/list", json!({})).await;
    // No tool argument travels in an HTTP header, where the network sees it
    assert!(!list.to_string().contains("x-mcp-header"));
    for name in tool_names(&list) {
        for word in SETTINGS_WORDS {
            // search_stations filters stations; its name has no such word
            assert!(!name.contains(word), "{name} names {word:?}");
        }
    }

    // Resources are the widget's pages and nothing else: `ui://` addresses
    // holding HTML. There is one, the player card. No templates, since a
    // template's address is made up by the caller.
    let resources = s.modern("resources/list", json!({})).await;
    {
        let resources = resources["result"]["resources"]
            .as_array()
            .expect("resources");
        let uris: Vec<_> = resources.iter().map(|r| &r["uri"]).collect();
        assert_eq!(uris, [widget::PLAYER_URI], "the card is the only resource");
        for resource in resources {
            let uri = resource["uri"].as_str().unwrap_or_default();
            assert!(uri.starts_with("ui://"), "{uri} is not a widget page");
            let mime = resource["mimeType"].as_str().unwrap_or_default();
            assert!(mime.starts_with("text/html"), "{uri} is {mime:?}, not HTML");
            let described = resource.to_string().to_lowercase();
            for word in SETTINGS_WORDS {
                assert!(!described.contains(word), "{uri} names {word:?}");
            }
        }
    }
    let templates = s.modern("resources/templates/list", json!({})).await;
    if templates["error"]["code"] != -32601 {
        assert_eq!(templates["result"]["resourceTemplates"], json!([]));
    }
    // Nothing answers for an address that isn't a widget page
    for uri in [
        "radiotrope://settings",
        "radiotrope://config",
        "file:///config.json",
        "ui://radiotrope/settings.html",
        "ui://radiotrope/player.html/../config.json",
        "ui://radiotrope/",
    ] {
        let read = s.modern("resources/read", json!({"uri": uri})).await;
        assert!(read["error"].is_object(), "{uri} can be read: {read}");
    }
    assert_the_card_keeps_the_rule(&s.modern("tools/list", json!({})).await);
    let prompts = s.modern("prompts/list", json!({})).await;
    assert_eq!(prompts["error"]["code"], -32601, "{prompts}");

    // An answer is an answer: no tool asks the user anything through the
    // agent (`input_required`). The play tools are where one would be
    // tempted ("turn on Report Play Count?").
    for (tool, arguments) in [
        (
            "play_url",
            json!({"url": "http://jazz.test/stream", "wait_seconds": 0}),
        ),
        ("play_station", json!({"id": "jazz-id", "wait_seconds": 0})),
        ("start_recording", json!({})),
    ] {
        let reply = s
            .modern("tools/call", json!({"name": tool, "arguments": arguments}))
            .await;
        assert_eq!(reply["result"]["resultType"], "complete", "{tool}: {reply}");
    }

    let mut s = Session::start(Duration::ZERO).await;
    let init = s.legacy_handshake("2025-11-25").await;
    assert_allowed_capabilities(&init["capabilities"]);
    let prompts = s.request("prompts/list", json!({})).await;
    assert_eq!(prompts["error"]["code"], -32601, "{prompts}");
    s.call(
        "play_url",
        json!({"url": "http://jazz.test/stream", "wait_seconds": 0}),
    )
    .await;
    // The server asks the client for nothing: after all of the above, not
    // one request (elicitation, sampling, roots) has come the other way
    assert!(s.read_within(Duration::from_millis(200)).await.is_none());
}

/// What the card's page does, read from its HTML: it calls its seven tools
/// and no other, names no setting, and loads nothing from anywhere
fn assert_the_card_keeps_the_rule(tool_list: &Value) {
    let html = include_str!("player_widget.html");
    // The tools the card may call: playback, volume, the favorites it steps
    // through, and the read-only status. To add one, read the rule first.
    const CARD_TOOLS: [&str; 7] = [
        "get_status",
        "list_favorites",
        "play_favorite",
        "play_url",
        "stop",
        "set_volume",
        "set_muted",
    ];
    // Every tool the server has, looked for by name in the page, so a tool
    // added to the page is seen here whatever the page's code looks like
    let mut called = Vec::new();
    for name in tool_names(tool_list) {
        if html.contains(&format!("\"{name}\"")) {
            called.push(name);
        }
    }
    called.sort_unstable();
    let mut allowed = CARD_TOOLS.to_vec();
    allowed.sort_unstable();
    assert_eq!(called, allowed, "the tools the card calls");
    // The page has one way to call a tool, and gives it names from its list
    assert_eq!(html.matches("\"tools/call\"").count(), 1);
    let calls = html.matches("callTool(").count();
    assert!(calls > CARD_TOOLS.len(), "{calls}");
    // All but `function callTool(` itself
    assert_eq!(html.matches("callTool(TOOLS.").count(), calls - 1);

    let lower = html.to_lowercase();
    for word in SETTINGS_WORDS {
        assert!(!lower.contains(word), "the card names {word:?}");
    }
    // Nothing is loaded and nothing is sent: no address at all in the page,
    // no way to make a request, and none of the bridge's ways out of the
    // card (opening a link, writing in the chat, asking the model)
    for way_out in [
        "http:",
        "https:",
        "//",
        "url(",
        "@import",
        "<link",
        "<iframe",
        "<img",
        "<form",
        " src=",
        "fetch(",
        "xmlhttprequest",
        "websocket",
        "eventsource",
        "sendbeacon",
        "importscripts",
        "eval(",
        "innerhtml",
        "document.write",
        "localstorage",
        "sessionstorage",
        "cookie",
        "ui/open-link",
        "ui/message",
        "ui/update-model-context",
        "sampling/",
    ] {
        // `//` also starts this file's comments in the script: those lines
        // are comments, not addresses
        let found = lower.lines().any(|line| {
            let code = line.trim_start();
            !(way_out == "//" && code.starts_with("//")) && {
                let code = match (way_out, code.find(" // ")) {
                    ("//", Some(at)) => &code[..at],
                    _ => code,
                };
                code.contains(way_out)
            }
        });
        assert!(!found, "the card has {way_out:?}");
    }
}

/// The capabilities are tools and the player card: its page as a read-only
/// resource, and the MCP Apps extension. Exactly these.
#[tokio::test]
async fn the_capabilities_are_tools_and_the_player_card() {
    let wanted = json!({
        "tools": {},
        "resources": {},
        "extensions": {"io.modelcontextprotocol/ui": {}}
    });
    let mut s = Session::start(Duration::ZERO).await;
    let discover = s.modern("server/discover", json!({})).await;
    assert_eq!(discover["result"]["capabilities"], wanted);
    let mut s = Session::start(Duration::ZERO).await;
    let init = s.legacy_handshake("2025-11-25").await;
    assert_eq!(init["capabilities"], wanted);
}

/// MCP Apps (spec 2026-01-26): the card's page is listed and read as
/// `text/html;profile=mcp-app`, and asks the chat app's sandbox for nothing
#[tokio::test]
async fn the_player_card_is_served_as_an_mcp_app() {
    let no_domains = json!({
        "connectDomains": [],
        "resourceDomains": [],
        "frameDomains": [],
        "baseUriDomains": []
    });
    for modern in [true, false] {
        let mut s = Session::start(Duration::ZERO).await;
        if !modern {
            s.legacy_handshake("2025-11-25").await;
        }
        let list = s.ask(modern, "resources/list", json!({})).await;
        let listed = &list["result"]["resources"];
        assert_eq!(listed.as_array().map(Vec::len), Some(1), "{list}");
        assert_eq!(listed[0]["uri"], "ui://radiotrope/player.html");
        assert_eq!(listed[0]["mimeType"], "text/html;profile=mcp-app");
        assert_eq!(listed[0]["name"], "player");
        assert_eq!(listed[0]["title"], "Radiotrope player");
        assert_eq!(listed[0]["_meta"]["ui"]["csp"], no_domains);
        assert_eq!(listed[0]["_meta"]["ui"]["prefersBorder"], true);
        assert!(list["result"]["nextCursor"].is_null(), "{list}");

        let read = s
            .ask(
                modern,
                "resources/read",
                json!({"uri": "ui://radiotrope/player.html"}),
            )
            .await;
        let contents = read["result"]["contents"].as_array().expect("contents");
        assert_eq!(contents.len(), 1, "{read}");
        let page = &contents[0];
        assert_eq!(page["uri"], "ui://radiotrope/player.html");
        assert_eq!(page["mimeType"], "text/html;profile=mcp-app");
        // The sandbox's policy is built from this: every list empty, so no
        // request and nothing loaded from outside the page
        assert_eq!(page["_meta"]["ui"]["csp"], no_domains);
        assert_eq!(page["_meta"]["ui"]["prefersBorder"], true);
        assert!(page["_meta"]["ui"]["permissions"].is_null());
        assert!(page["_meta"]["ui"]["domain"].is_null());
        assert!(page["blob"].is_null());
        let html = page["text"].as_str().expect("the page's text");
        assert_eq!(html, include_str!("player_widget.html"));
        assert_eq!(listed[0]["size"], html.len());
        assert!(html.starts_with("<!DOCTYPE html>"));
        // The page's own policy, for a chat app that adds none
        assert!(html.contains(
            "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
             script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; \
             base-uri 'none'; form-action 'none'\">"
        ));
        // It speaks the version of the bridge this was written for
        assert!(html.contains("var PROTOCOL = \"2026-01-26\";"));

        // An address that isn't the card's: an error, not an empty answer
        let other = s
            .ask(
                modern,
                "resources/read",
                json!({"uri": "ui://radiotrope/other.html"}),
            )
            .await;
        // (the code for a resource that isn't there: 2026-07-28 changed it)
        let not_found = if modern { -32602 } else { -32002 };
        assert_eq!(other["error"]["code"], not_found, "{other}");
        assert_eq!(other["error"]["message"], "No such resource");
        let templates = s.ask(modern, "resources/templates/list", json!({})).await;
        assert_eq!(templates["result"]["resourceTemplates"], json!([]));
        // Nothing to subscribe to
        let subscribe = s
            .ask(
                modern,
                "resources/subscribe",
                json!({"uri": "ui://radiotrope/player.html"}),
            )
            .await;
        assert!(subscribe["error"].is_object(), "{subscribe}");
    }
}

/// The card is drawn under the answer of a play tool and of get_status:
/// those four name its page in `_meta.ui.resourceUri`, and no other tool
/// does. No tool is hidden from the model or from the card.
#[tokio::test]
async fn the_play_tools_and_the_status_name_the_card() {
    let mut s = Session::start(Duration::ZERO).await;
    let list = s.modern("tools/list", json!({})).await;
    let mut with_card = Vec::new();
    for tool in list["result"]["tools"].as_array().unwrap() {
        let meta = &tool["_meta"];
        if meta.is_null() {
            continue;
        }
        assert_eq!(
            *meta,
            json!({"ui": {"resourceUri": "ui://radiotrope/player.html"}}),
            "{tool}"
        );
        with_card.push(tool["name"].as_str().unwrap());
    }
    assert_eq!(
        with_card,
        ["get_status", "play_favorite", "play_station", "play_url"]
    );
    // An older client gets the same list
    let mut s = Session::start(Duration::ZERO).await;
    s.legacy_handshake("2025-11-25").await;
    let legacy = s.request("tools/list", json!({})).await;
    assert_eq!(legacy["result"]["tools"], list["result"]["tools"]);

    // A client without MCP Apps gets the text answer it always got
    let played = s
        .call(
            "play_url",
            json!({"url": "http://jazz.test/stream", "wait_seconds": 0}),
        )
        .await;
    assert!(text(&played).starts_with("Starting "), "{played}");
    assert!(played["_meta"].is_null(), "{played}");
}

/// The card in a real browser: the stand-in chat app in
/// widget_test_host.html follows the host side of MCP Apps, and its checks
/// press every button. Needs Chromium or Chrome, so it runs only where
/// `RADIOTROPE_WIDGET_BROWSER` names one:
///
/// ```sh
/// RADIOTROPE_WIDGET_BROWSER=/usr/bin/chromium cargo test -p radiotrope-app the_card_works
/// ```
#[test]
fn the_card_works_in_a_browser() {
    let Some(browser) = std::env::var_os("RADIOTROPE_WIDGET_BROWSER") else {
        eprintln!("skipped: RADIOTROPE_WIDGET_BROWSER is not set");
        return;
    };
    let dir = TempDir(std::env::temp_dir().join(format!("radiotrope-widget-{}", rand_suffix())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let widget = serde_json::to_string(include_str!("player_widget.html")).unwrap();
    let page = include_str!("widget_test_host.html")
        .replace("/*WIDGET_HTML*/\"\"", &widget.replace("</", "<\\/"));
    let file = dir.0.join("host.html");
    std::fs::write(&file, page).unwrap();
    let output = std::process::Command::new(browser)
        .args(["--headless=new", "--disable-gpu", "--no-first-run"])
        // Virtual time runs in the page's own process: keep the card there
        .arg("--disable-features=IsolateSandboxedIframes")
        .arg("--virtual-time-budget=60000")
        .arg(format!(
            "--user-data-dir={}",
            dir.0.join("profile").display()
        ))
        .arg("--dump-dom")
        .arg(format!("file://{}#test=1", file.display()))
        .output()
        .expect("the browser starts");
    let dom = String::from_utf8_lossy(&output.stdout);
    let result = dom
        .split("<pre id=\"result\">")
        .nth(1)
        .and_then(|rest| rest.split("</pre>").next())
        .unwrap_or("no result");
    assert!(result.starts_with("PASS"), "{result}");
}

/// A play tool waits for the station, up to 30 s. A client that cancels the
/// call ends the wait at once; the station it started carries on.
#[tokio::test]
async fn a_cancelled_play_stops_waiting_at_once() {
    for modern in [false, true] {
        let mut s = Session::start(Duration::ZERO).await;
        if !modern {
            s.legacy_handshake("2025-11-25").await;
        }
        let with_meta = |mut params: Value| {
            if modern {
                params["_meta"] = modern_meta();
            }
            params
        };
        s.send(json!({"jsonrpc": "2.0", "id": 70, "method": "tools/call",
            "params": with_meta(json!({"name": "play_url",
                "arguments": {"url": "http://slow.test/stream", "wait_seconds": 30}}))}))
            .await;
        // The player gets the station and is slow with it. The call holds
        // the other end of `taken` for as long as it waits.
        let asked = std::time::Instant::now();
        let taken = loop {
            match s.commands.try_recv() {
                Ok(AppCommand::Play { taken, .. }) => break taken.unwrap(),
                Ok(_) => panic!("not a play"),
                Err(_) => {
                    assert!(asked.elapsed() < Duration::from_secs(5), "no play");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        };
        assert!(s.read_within(Duration::from_millis(300)).await.is_none());
        assert!(!taken.is_closed(), "the call must be waiting");

        s.send(
            json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": with_meta(json!({"requestId": 70, "reason": "the user moved on"}))}),
        )
        .await;
        let cancelled = std::time::Instant::now();
        while !taken.is_closed() {
            assert!(
                cancelled.elapsed() < Duration::from_secs(2),
                "still waiting after the cancel (modern: {modern})"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // A cancelled call gets no answer (`request` checks the next reply
        // is its own), and the connection carries on
        let status = s
            .request(
                "tools/call",
                with_meta(json!({"name": "get_status", "arguments": {}})),
            )
            .await;
        assert_eq!(status["result"]["isError"], false, "{status}");
    }
}
