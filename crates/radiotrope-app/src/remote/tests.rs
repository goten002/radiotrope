//! The Remote API end to end, over real HTTPS on this computer, with the
//! player's certificate pinned as the app pins it

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{unbounded, Receiver};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use radiotrope_app::data::favorites::FavoritesManager;
use radiotrope_app::data::remote::RemoteStore;
use radiotrope_app::data::remote_cert::{self, PlayerCert};
use radiotrope_app::data::types::{url_to_id, Favorite, Station, Stream};
use radiotrope_app::providers::{
    Category, CategoryType, ProviderRegistry, SearchResults, StationFilter, StationProvider,
};

use super::pairing::Pairing;
use super::server::{self, is_local, Shared};
use super::WindowHooks;
use crate::app::state::RecordingSettingsChange;
use crate::app::state::{AppCommand, AppSnapshot};
use crate::control::Control;
use radiotrope_app::providers::SearchOrder;

struct Player {
    shared: Shared,
    /// Accents the window was told to show
    accents: Arc<Mutex<Vec<String>>>,
    /// Favorites the window was told were edited: old and new names
    edits: Arc<Mutex<Vec<(String, String)>>>,
    /// Recording settings the window was told to save
    recording_changes: Arc<Mutex<Vec<RecordingSettingsChange>>>,
    /// The other streams of each station started, tried when its default
    /// doesn't connect
    backups: Arc<Mutex<Vec<Vec<String>>>>,
    /// The last filter the directory was searched with
    searched: Arc<Mutex<Option<StationFilter>>>,
    port: u16,
    _server: server::Server,
    state: Arc<Mutex<AppSnapshot>>,
    dir: std::path::PathBuf,
    /// The fingerprint of the certificate the player serves
    fingerprint: String,
}

/// A connection to the player, over TLS
type Conn = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;

/// Accepts only the certificate with this fingerprint, as the app does
#[derive(Debug)]
struct Pinned {
    fingerprint: String,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if remote_cert::fingerprint(end_entity) == self.fingerprint {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("not the paired player".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Connect to the player on `port`, accepting only the certificate with
/// `fingerprint`
async fn connect_pinned(port: u16, fingerprint: &str) -> std::io::Result<Conn> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned {
            fingerprint: fingerprint.to_string(),
            provider,
        }))
        .with_no_client_auth();
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    let name = rustls::pki_types::ServerName::try_from("radiotrope.local").unwrap();
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
}

/// Read until the other side closes; a close without TLS's goodbye counts
/// as the end too
async fn read_all(stream: &mut Conn, into: &mut Vec<u8>) -> std::io::Result<()> {
    match stream.read_to_end(into).await {
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(()),
        other => other.map(|_| ()),
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Swing FM's streams: the default first, then two backups
const SWING: [&str; 3] = [
    "http://swing.test/hq",
    "http://swing.test/lq",
    "http://swing.test/hls",
];

/// A directory with one station of three streams and one of a single
/// stream; it keeps the last filter it was searched with
struct FakeDirectory {
    searched: Arc<Mutex<Option<StationFilter>>>,
}

fn swing_fm() -> Station {
    Station::new("Swing FM", SWING[0])
        .with_provider("fake", Some("swing-id".to_string()))
        .with_streams(vec![
            Stream::new(SWING[0]).with_audio_info(Some("AAC".into()), Some(128)),
            Stream::new(SWING[1]).with_audio_info(Some("MP3".into()), Some(64)),
            Stream::new(SWING[2]),
        ])
}

impl StationProvider for FakeDirectory {
    fn name(&self) -> &'static str {
        "Fake"
    }
    fn id(&self) -> &'static str {
        "fake"
    }
    fn search(&self, _: &str, _: usize, _: usize) -> radiotrope_app::error::Result<SearchResults> {
        Ok(SearchResults::empty())
    }
    fn search_filtered(
        &self,
        filter: &StationFilter,
        limit: usize,
        _: usize,
    ) -> radiotrope_app::error::Result<SearchResults> {
        *self.searched.lock().unwrap() = Some(filter.clone());
        let news = Station::new("News 24", "http://news.test/stream")
            .with_provider("fake", Some("news-id".to_string()));
        let stations: Vec<Station> = [swing_fm(), news].into_iter().take(limit).collect();
        Ok(SearchResults {
            stations,
            total: Some(1234),
            has_more: true,
        })
    }
    fn browse_categories(&self) -> radiotrope_app::error::Result<Vec<Category>> {
        Ok(vec![
            Category::new("jazz", "jazz", CategoryType::Genre).with_station_count(900),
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
        Ok((id == "swing-id").then(swing_fm))
    }
}

/// A directory that can't be reached
struct DownDirectory;

impl StationProvider for DownDirectory {
    fn name(&self) -> &'static str {
        "Down"
    }
    fn id(&self) -> &'static str {
        "down"
    }
    fn search(&self, _: &str, _: usize, _: usize) -> radiotrope_app::error::Result<SearchResults> {
        Err(radiotrope_app::error::AppError::Config("down".into()))
    }
    fn search_filtered(
        &self,
        _: &StationFilter,
        _: usize,
        _: usize,
    ) -> radiotrope_app::error::Result<SearchResults> {
        Err(radiotrope_app::error::AppError::Config("down".into()))
    }
    fn browse_categories(&self) -> radiotrope_app::error::Result<Vec<Category>> {
        Ok(vec![])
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
    fn get_station(&self, _: &str) -> radiotrope_app::error::Result<Option<Station>> {
        Ok(None)
    }
}

impl Player {
    fn start() -> Self {
        Self::start_with(ProviderRegistry::new(), Default::default())
    }

    /// A player with [`FakeDirectory`] and one that can't be reached
    fn with_a_directory_down() -> Self {
        let mut providers = ProviderRegistry::new();
        providers.register(Box::new(FakeDirectory {
            searched: Default::default(),
        }));
        providers.register(Box::new(DownDirectory));
        Self::start_with(providers, Default::default())
    }

    /// A player whose directory is [`FakeDirectory`]
    fn with_directory() -> Self {
        let searched: Arc<Mutex<Option<StationFilter>>> = Default::default();
        let mut providers = ProviderRegistry::new();
        providers.register(Box::new(FakeDirectory {
            searched: searched.clone(),
        }));
        Self::start_with(providers, searched)
    }

    fn start_with(
        providers: ProviderRegistry,
        searched: Arc<Mutex<Option<StationFilter>>>,
    ) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("radiotrope-remote-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cmd_tx, commands) = unbounded();
        let state = Arc::new(Mutex::new(AppSnapshot::default()));
        let mut favs = FavoritesManager::new();
        favs.add(Favorite::new("Jazz FM", "http://jazz.test/stream"))
            .unwrap();
        // Saved, as a player's favorites come from their file
        favs.save_to(&dir.join("favorites.json")).unwrap();
        let favorites = Arc::new(Mutex::new(favs));
        let control = Control::new(cmd_tx, state.clone(), favorites)
            .with_test_setup(providers, dir.join("favorites.json"));
        let backups: Arc<Mutex<Vec<Vec<String>>>> = Default::default();
        fake_controller(commands, state.clone(), backups.clone());
        let store_path = dir.join("remote.json");
        let store = RemoteStore::load_or_create_at(&store_path).unwrap();
        let cert = PlayerCert::load_or_create_at(&dir.join("remote-cert.pem")).unwrap();
        let accents = Arc::new(Mutex::new(Vec::new()));
        let edits = Arc::new(Mutex::new(Vec::new()));
        let recording_changes = Arc::new(Mutex::new(Vec::new()));
        let (shown_accents, shown_edits) = (accents.clone(), edits.clone());
        let saved_recording = recording_changes.clone();
        let window = WindowHooks {
            accent: Some(Box::new(move |hex| shown_accents.lock().unwrap().push(hex))),
            favorite_edited: Some(Box::new(move |old: Favorite, new: Favorite| {
                shown_edits
                    .lock()
                    .unwrap()
                    .push((old.name().to_string(), new.name().to_string()))
            })),
            recording_settings: Some(Box::new(move |change| {
                saved_recording.lock().unwrap().push(change)
            })),
        };
        let shared = Shared {
            control,
            store: Arc::new(Mutex::new(store)),
            store_path: Some(store_path),
            pairing: Arc::new(Mutex::new(Pairing::default())),
            name: Arc::from("Test PC"),
            logos: None,
            web_logos: None,
            changes: Arc::new(AtomicU64::new(0)),
            window: Arc::new(window),
            calls: Default::default(),
            tls: server::tls_config(&cert).unwrap(),
            recordings: Default::default(),
            presence: Default::default(),
        };
        let server = server::start(SocketAddr::from(([127, 0, 0, 1], 0)), shared.clone()).unwrap();
        Player {
            port: server.port(),
            shared,
            accents,
            edits,
            recording_changes,
            backups,
            searched,
            _server: server,
            state,
            dir,
            fingerprint: cert.fingerprint(),
        }
    }

    /// A connection to the player, its certificate checked
    async fn connect(&self) -> Conn {
        connect_pinned(self.port, &self.fingerprint).await.unwrap()
    }

    /// Send a request; the status and the JSON body (Null when empty)
    async fn request(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        self.request_with(method, path, token, body, "").await
    }

    async fn request_with(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
        extra_headers: &str,
    ) -> (u16, Value) {
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let auth = token
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}{extra_headers}\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut stream = self.connect().await;
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(15),
            read_all(&mut stream, &mut response),
        )
        .await
        .expect("no answer within 15 s")
        .unwrap();
        let text = String::from_utf8_lossy(&response).to_string();
        let status = text[9..12].parse().unwrap();
        let body = text.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
        (status, serde_json::from_str(body).unwrap_or(Value::Null))
    }

    /// Send a request; the status, the headers as text and the raw body
    async fn request_raw(&self, method: &str, path: &str, headers: &str) -> (u16, String, Vec<u8>) {
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{headers}Connection: close\r\n\r\n"
        );
        let mut stream = self.connect().await;
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(15),
            read_all(&mut stream, &mut response),
        )
        .await
        .expect("no answer within 15 s")
        .unwrap();
        let split = response
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("headers end");
        let head = String::from_utf8_lossy(&response[..split]).to_string();
        let mut body = response[split + 4..].to_vec();
        // Read without knowing its length: undo the chunks
        if head
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
        {
            body = unchunk(&body);
        }
        (head[9..12].parse().unwrap(), head, body)
    }

    /// Pair a phone the way the app does; its token
    async fn pair(&self, device_id: &str) -> String {
        let (status, started) = self
            .request(
                "POST",
                "/v1/pair",
                None,
                Some(json!({"device_id": device_id, "device_name": "Pixel"})),
            )
            .await;
        assert_eq!(status, 202, "{started}");
        let pairing_id = started["pairing_id"].as_str().unwrap().to_string();
        let code = self.shown_code();
        let (status, paired) = self
            .request(
                "POST",
                &format!("/v1/pair/{pairing_id}/code"),
                None,
                Some(json!({ "code": code })),
            )
            .await;
        assert_eq!(status, 200, "{paired}");
        assert_eq!(paired["player_name"], "Test PC");
        paired["token"].as_str().unwrap().to_string()
    }

    /// GET `path` until `done` holds for its answer (2 s at most)
    async fn eventually(
        &self,
        path: &str,
        token: Option<&str>,
        done: impl Fn(&Value) -> bool,
    ) -> Value {
        let mut answer = Value::Null;
        for _ in 0..100 {
            answer = self.request("GET", path, token, None).await.1;
            if done(&answer) {
                return answer;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{path} never got there: {answer}");
    }

    fn shown_code(&self) -> String {
        self.shared
            .pairing
            .lock()
            .unwrap()
            .shown(Instant::now())
            .expect("the player shows a code")
            .code
    }
}

/// The body of a chunked response
fn unchunk(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(line_end) = data.windows(2).position(|w| w == b"\r\n") else {
            return out;
        };
        let size =
            usize::from_str_radix(std::str::from_utf8(&data[..line_end]).unwrap().trim(), 16)
                .unwrap();
        if size == 0 {
            return out;
        }
        let start = line_end + 2;
        out.extend_from_slice(&data[start..start + size]);
        data = &data[start + size + 2..];
    }
}

/// A header's value in a response's headers
fn header_value(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (n, v) = line.split_once(':')?;
        n.trim()
            .eq_ignore_ascii_case(name)
            .then(|| v.trim().to_string())
    })
}

/// Plays what it's told: starts, then plays 150 ms later
fn fake_controller(
    commands: Receiver<AppCommand>,
    state: Arc<Mutex<AppSnapshot>>,
    played_backups: Arc<Mutex<Vec<Vec<String>>>>,
) {
    std::thread::spawn(move || {
        while let Ok(cmd) = commands.recv() {
            match cmd {
                AppCommand::Play {
                    url,
                    name,
                    taken,
                    backups,
                    ..
                } => {
                    played_backups.lock().unwrap().push(backups);
                    {
                        let mut st = state.lock().unwrap();
                        st.play_seq += 1;
                        st.station_url = Some(url);
                        st.station_name = name;
                        st.is_resolving = true;
                        if let Some(taken) = taken {
                            let _ = taken.send(st.play_seq);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(150));
                    let mut st = state.lock().unwrap();
                    st.is_resolving = false;
                    st.playback = radiotrope::audio::PlaybackState::Playing;
                }
                AppCommand::Stop => {
                    state.lock().unwrap().playback = radiotrope::audio::PlaybackState::Stopped;
                }
                AppCommand::SetEqPreset(name) => {
                    let preset = radiotrope::audio::find_preset(&name).unwrap();
                    let mut st = state.lock().unwrap();
                    st.eq_gains = preset.gains;
                    st.eq_preset_name = Some(name);
                    st.eq_preamp = preset.preamp_db();
                }
                AppCommand::SetEqGains(gains) => {
                    let mut st = state.lock().unwrap();
                    st.eq_gains = gains;
                    st.eq_preset_name = None;
                }
                AppCommand::SetEqPreamp(db) => state.lock().unwrap().eq_preamp = db,
                AppCommand::SetEqEnabled(on) => state.lock().unwrap().eq_enabled = on,
                AppCommand::SetMatchVolume(on) => state.lock().unwrap().match_volume = on,
                AppCommand::SetLevelTarget(target) => state.lock().unwrap().level_target = target,
                AppCommand::SetHissReducer(level) => state.lock().unwrap().hiss = level,
                AppCommand::SetCrackleFilter(level) => state.lock().unwrap().crackle = level,
                AppCommand::SetHumFilter(on) => state.lock().unwrap().hum_filter = on,
                AppCommand::SetRumbleFilter(on) => state.lock().unwrap().rumble_filter = on,
                AppCommand::SetSmoothSwitching(on) => state.lock().unwrap().smooth_switching = on,
                AppCommand::SaveScheduleEntry { mut entry, reply } => {
                    let mut st = state.lock().unwrap();
                    if entry.id == 0 {
                        entry.id = st.schedule.iter().map(|e| e.id).max().unwrap_or(0) + 1;
                    }
                    let id = entry.id;
                    st.schedule.retain(|e| e.id != id);
                    st.schedule.push(entry);
                    let _ = reply.unwrap().send(Ok(id));
                }
                AppCommand::RemoveScheduleEntry { id, reply } => {
                    let mut st = state.lock().unwrap();
                    let before = st.schedule.len();
                    st.schedule.retain(|e| e.id != id);
                    let found = st.schedule.len() < before;
                    let _ = reply
                        .unwrap()
                        .send(if found { Ok(()) } else { Err("gone".into()) });
                }
                AppCommand::SetScheduleEntryEnabled { id, enabled, reply } => {
                    let mut st = state.lock().unwrap();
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

/// Updates are the user's to start, in the window: a paired phone has no
/// address that looks for one or installs one
#[tokio::test]
async fn a_phone_cannot_start_an_update() {
    let player = Player::start();
    let token = player.pair("phone-1").await;
    for path in [
        "/v1/update",
        "/v1/updates",
        "/v1/update/check",
        "/v1/update/download",
        "/v1/update/install",
        "/v1/restart",
    ] {
        for method in ["GET", "POST"] {
            let (status, _) = player.request(method, path, Some(&token), None).await;
            assert_eq!(status, 404, "{method} {path}");
        }
    }
}

#[tokio::test]
async fn anyone_on_the_network_sees_who_the_player_is() {
    let player = Player::start();
    let (status, info) = player.request("GET", "/v1/info", None, None).await;
    assert_eq!(status, 200);
    assert_eq!(info["name"], "Test PC");
    assert_eq!(info["api"], 2);
    assert_eq!(info["paired"], false);
    assert_eq!(info["id"].as_str().unwrap().len(), 32);
}

#[tokio::test]
async fn info_lists_the_features_beyond_the_base_api() {
    let player = Player::start();
    let (status, info) = player.request("GET", "/v1/info", None, None).await;
    assert_eq!(status, 200);
    // The additions keep the API at 2; phones tell this desktop by its features
    assert_eq!(info["api"], 2);
    assert_eq!(
        info["features"],
        json!([
            "streams",
            "favorite_streams_edit",
            "order_most_played",
            "search_total",
            "category_filter",
            "programme_categories",
        ])
    );
    // The same list for a paired phone
    let token = player.pair("phone-1").await;
    let (_, paired) = player.request("GET", "/v1/info", Some(&token), None).await;
    assert_eq!(paired["features"], info["features"]);
}

#[tokio::test]
async fn only_paired_phones_reach_the_player() {
    let player = Player::start();
    let (status, body) = player.request("GET", "/v1/state", None, None).await;
    assert_eq!(status, 401);
    assert_eq!(body["code"], "not_paired");
    let (status, _) = player
        .request("GET", "/v1/state", Some(&"0".repeat(64)), None)
        .await;
    assert_eq!(status, 401);

    let token = player.pair("phone-1").await;
    let (status, state) = player.request("GET", "/v1/state", Some(&token), None).await;
    assert_eq!(status, 200, "{state}");
    assert_eq!(state["playback"], "stopped");
    assert_eq!(state["accent"], "#f7931e");
    let (_, info) = player.request("GET", "/v1/info", Some(&token), None).await;
    assert_eq!(info["paired"], true);

    // The pairing is kept on disk
    let saved = RemoteStore::load_or_create_at(&player.dir.join("remote.json")).unwrap();
    assert!(saved.find_by_token(&token).is_some());

    // Unpairing ends it
    let (status, _) = player
        .request("DELETE", "/v1/pair", Some(&token), None)
        .await;
    assert_eq!(status, 204);
    let (status, _) = player.request("GET", "/v1/state", Some(&token), None).await;
    assert_eq!(status, 401);
}

#[tokio::test]
async fn a_wrong_code_says_how_many_tries_are_left() {
    let player = Player::start();
    let (_, started) = player
        .request(
            "POST",
            "/v1/pair",
            None,
            Some(json!({"device_id": "phone-1", "device_name": "Pixel"})),
        )
        .await;
    let id = started["pairing_id"].as_str().unwrap();
    let wrong = format!(
        "{:04}",
        (player.shown_code().parse::<u32>().unwrap() + 1) % 10_000
    );
    let (status, body) = player
        .request(
            "POST",
            &format!("/v1/pair/{id}/code"),
            None,
            Some(json!({ "code": wrong })),
        )
        .await;
    assert_eq!(status, 403);
    assert_eq!(body["code"], "wrong_code");
    assert_eq!(body["tries_left"], 2);

    // Another phone waits its turn
    let (status, body) = player
        .request(
            "POST",
            "/v1/pair",
            None,
            Some(json!({"device_id": "phone-2", "device_name": "iPhone"})),
        )
        .await;
    assert_eq!(status, 409);
    assert_eq!(body["code"], "pairing_busy");
}

#[tokio::test]
async fn a_phone_plays_a_favorite_and_sets_the_volume() {
    let player = Player::start();
    let token = player.pair("phone-1").await;
    let id = url_to_id("http://jazz.test/stream");
    let (status, body) = player
        .request(
            "POST",
            "/v1/play",
            Some(&token),
            Some(json!({ "favorite_id": id })),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"], "playing");

    let (status, _) = player
        .request(
            "PUT",
            "/v1/volume",
            Some(&token),
            Some(json!({"volume": 35})),
        )
        .await;
    assert_eq!(status, 204);
    let (_, state) = player.request("GET", "/v1/state", Some(&token), None).await;
    assert_eq!(state["playback"], "playing");
    assert_eq!(state["station"]["name"], "Jazz FM");
    assert_eq!(state["volume"], 35);

    let (status, body) = player
        .request(
            "POST",
            "/v1/play",
            Some(&token),
            Some(json!({ "favorite_id": "nope" })),
        )
        .await;
    assert_eq!(status, 404);
    assert_eq!(body["code"], "no_favorite");

    let (status, _) = player
        .request(
            "PUT",
            "/v1/volume",
            Some(&token),
            Some(json!({"volume": 101})),
        )
        .await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn the_event_stream_starts_with_the_state_and_follows_it() {
    let player = Player::start();
    let token = player.pair("phone-1").await;
    let mut stream = player.connect().await;
    let request = format!(
        "GET /v1/events HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();

    async fn read_until(stream: &mut Conn, seen: &mut String, needle: &str) {
        let mut buf = [0u8; 4096];
        while !seen.contains(needle) {
            let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
                .await
                .expect("no event within 5 s")
                .unwrap();
            assert!(n > 0, "stream closed: {seen}");
            seen.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    }
    let mut seen = String::new();
    read_until(&mut stream, &mut seen, "\"volume\":100").await;
    assert!(seen.contains("text/event-stream"));
    assert!(seen.contains("event: state"));

    player.state.lock().unwrap().volume = 0.2;
    read_until(&mut stream, &mut seen, "\"volume\":20").await;
}

#[tokio::test]
async fn a_phone_is_connected_while_its_event_stream_is_open() {
    use super::presence::{self, GRACE};
    let player = Player::start();
    let token = player.pair("phone-1").await;
    // Pairing alone isn't a connected app
    let connected =
        |at: Instant| presence::lock(&player.shared.presence).is_connected("phone-1", at);
    assert!(!connected(Instant::now()));

    let mut stream = player.connect().await;
    let request = format!(
        "GET /v1/events HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buf = [0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
        .await
        .expect("no event within 5 s")
        .unwrap();
    assert!(n > 0);
    // Open: connected even past the grace
    assert!(connected(Instant::now() + GRACE * 2));

    // Closed: only the grace is left
    drop(stream);
    let started = Instant::now();
    while connected(Instant::now() + GRACE) {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the stream stays counted"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(connected(Instant::now()));
}

#[tokio::test]
async fn web_pages_are_refused() {
    let player = Player::start();
    let (status, body) = player
        .request_with(
            "GET",
            "/v1/info",
            None,
            None,
            "Origin: https://evil.example\r\n",
        )
        .await;
    assert_eq!(status, 403);
    assert_eq!(body["code"], "web_page");
}

#[tokio::test]
async fn plain_http_gets_no_answer() {
    let player = Player::start();
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", player.port))
        .await
        .unwrap();
    stream
        .write_all(b"GET /v1/info HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await
        .unwrap();
    let mut response = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(15), stream.read_to_end(&mut response))
        .await
        .expect("closed within 15 s");
    assert!(!String::from_utf8_lossy(&response).contains("Test PC"));
}

#[tokio::test]
async fn a_phone_refuses_a_player_with_another_certificate() {
    let player = Player::start();
    let (other, _) = PlayerCert::generate().unwrap();
    assert!(connect_pinned(player.port, &other.fingerprint())
        .await
        .is_err());
    assert!(connect_pinned(player.port, &player.fingerprint)
        .await
        .is_ok());
}

#[tokio::test]
async fn a_phone_pairs_with_the_qr_code_once() {
    let player = Player::start();
    let secret = player
        .shared
        .pairing
        .lock()
        .unwrap()
        .start_qr(Instant::now())
        .unwrap();
    let pair = json!({"secret": secret, "device_id": "phone-qr", "device_name": "Pixel"});
    let (status, paired) = player
        .request("POST", "/v1/pair/qr", None, Some(pair.clone()))
        .await;
    assert_eq!(status, 200, "{paired}");
    let token = paired["token"].as_str().unwrap();
    let (status, _) = player.request("GET", "/v1/state", Some(token), None).await;
    assert_eq!(status, 200);

    // Used: the same code pairs nobody else
    let again = json!({"secret": secret, "device_id": "phone-2"});
    let (status, body) = player
        .request("POST", "/v1/pair/qr", None, Some(again))
        .await;
    assert_eq!(status, 401);
    assert_eq!(body["code"], "bad_qr");

    // A made-up secret, with no code shown
    let made_up = json!({"secret": "00".repeat(16), "device_id": "phone-3"});
    let (status, _) = player
        .request("POST", "/v1/pair/qr", None, Some(made_up))
        .await;
    assert_eq!(status, 401);
}

#[test]
fn the_qr_code_holds_what_the_phone_needs() {
    let payload = super::qr_payload(
        "ab",
        "cd",
        "ef",
        &["192.168.1.20:8766".into(), "10.0.0.2:8766".into()],
    );
    assert_eq!(
        payload,
        "radiotrope://pair?v=2&id=ab&fp=cd&s=ef&a=192.168.1.20:8766,10.0.0.2:8766"
    );
}

#[test]
fn only_local_addresses_count_as_the_local_network() {
    let local = [
        "127.0.0.1",
        "192.168.1.20",
        "10.0.0.5",
        "172.16.3.4",
        "100.101.1.2",
        "::1",
        "fe80::1",
        "fd00::1",
    ];
    for ip in local {
        assert!(is_local(ip.parse::<IpAddr>().unwrap()), "{ip}");
    }
    for ip in ["8.8.8.8", "100.128.0.1", "2001:db8::1"] {
        assert!(!is_local(ip.parse::<IpAddr>().unwrap()), "{ip}");
    }
}

#[tokio::test]
async fn a_phone_saves_the_playing_station_by_url() {
    use radiotrope_app::data::types::{Station, Stream};
    let player = Player::start();
    let token = player.pair("phone-1").await;
    let url = "http://news.test/live";
    let station = Station::new("News", url)
        .with_provider("radiotrope", Some("news-id".into()))
        .with_streams(vec![
            Stream::new(url),
            Stream::new("http://news.test/backup"),
        ]);
    {
        let mut state = player.state.lock().unwrap();
        state.station_url = Some(url.into());
        state.station = Some(Arc::new(station.clone()));
    }
    let (status, added) = player
        .request(
            "POST",
            "/v1/favorites",
            Some(&token),
            Some(json!({"url":url})),
        )
        .await;
    assert_eq!(status, 201, "{added}");
    assert_eq!(added["provider_id"], "news-id");
    assert_eq!(added["name"], "News");
    let favorites = FavoritesManager::load_from(&player.dir.join("favorites.json")).unwrap();
    assert_eq!(favorites.get_by_url(url).unwrap().station, station);
}

#[tokio::test]
async fn a_phone_edits_orders_and_removes_favorites() {
    let player = Player::start();
    let token = player.pair("phone-1").await;
    let t = Some(token.as_str());
    let jazz = url_to_id("http://jazz.test/stream");

    let (status, list) = player.request("GET", "/v1/favorites", t, None).await;
    assert_eq!(status, 200, "{list}");
    assert_eq!(list["favorites"][0]["id"], jazz.as_str());
    assert_eq!(list["favorites"][0]["logo"], Value::Null);
    let rev = list["rev"].as_u64().unwrap();

    // A stream typed in, with a logo
    let (status, added) = player
        .request(
            "POST",
            "/v1/favorites",
            t,
            Some(json!({"url": "http://rock.test/live", "name": "Rock", "logo_url": "http://rock.test/l.png"})),
        )
        .await;
    assert_eq!(status, 201, "{added}");
    let rock = url_to_id("http://rock.test/live");
    assert_eq!(added["id"], rock.as_str());
    assert_eq!(added["logo"], format!("/v1/logos/{rock}"));
    let (_, state) = player.request("GET", "/v1/state", t, None).await;
    assert_ne!(state["favorites_rev"].as_u64().unwrap(), rev);

    // Rock first
    let (status, _) = player
        .request(
            "PUT",
            "/v1/favorites/order",
            t,
            Some(json!({"ids": [rock]})),
        )
        .await;
    assert_eq!(status, 204);
    let (_, list) = player.request("GET", "/v1/favorites", t, None).await;
    let names: Vec<&str> = list["favorites"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Rock", "Jazz FM"]);

    // A new name and stream: a new id, and the window hears of it
    let (status, edited) = player
        .request(
            "PATCH",
            &format!("/v1/favorites/{jazz}"),
            t,
            Some(json!({"name": "Jazz 24", "url": "https://jazz.test/hq"})),
        )
        .await;
    assert_eq!(status, 200, "{edited}");
    let jazz24 = url_to_id("https://jazz.test/hq");
    assert_eq!(edited["id"], jazz24.as_str());
    assert_eq!(
        player.edits.lock().unwrap().clone(),
        [("Jazz FM".to_string(), "Jazz 24".to_string())]
    );

    // Two favorites can't share a stream
    let (status, body) = player
        .request(
            "PATCH",
            &format!("/v1/favorites/{jazz24}"),
            t,
            Some(json!({"url": "http://rock.test/live"})),
        )
        .await;
    assert_eq!(status, 422);
    assert_eq!(
        body["message"],
        "Another favorite already has this stream URL"
    );
    let (status, body) = player
        .request("PATCH", "/v1/favorites/nope", t, Some(json!({"name": "x"})))
        .await;
    assert_eq!(status, 404);
    assert_eq!(body["code"], "no_favorite");
    let (status, _) = player
        .request(
            "PATCH",
            &format!("/v1/favorites/{jazz24}"),
            t,
            Some(json!({"url": "ftp://jazz.test/hq"})),
        )
        .await;
    assert_eq!(status, 400);

    let (status, _) = player
        .request("DELETE", &format!("/v1/favorites/{rock}"), t, None)
        .await;
    assert_eq!(status, 204);
    let (_, list) = player.request("GET", "/v1/favorites", t, None).await;
    assert_eq!(list["favorites"].as_array().unwrap().len(), 1);
    let (status, _) = player
        .request("DELETE", &format!("/v1/favorites/{rock}"), t, None)
        .await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn a_phone_copies_a_list_of_favorites_to_the_player() {
    let player = Player::start();
    let token = player.pair("phone-1").await;
    let t = Some(token.as_str());
    let names = |list: &Value| -> Vec<String> {
        list["favorites"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["name"].as_str().unwrap().to_string())
            .collect()
    };

    // Nothing to undo yet
    let (status, body) = player
        .request("POST", "/v1/favorites/import/undo", t, None)
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["code"], "nothing_to_undo");

    // As another player's GET /v1/favorites gives them
    let theirs = json!([
        {"name": "Rock", "url": "http://rock.test/live", "genres": ["rock"],
         "codec": "MP3", "bitrate_kbps": 128, "provider": "radio-browser",
         "provider_id": "uuid-1", "play_count": 9, "listen_seconds": 900},
        {"name": "Jazz elsewhere", "url": "http://jazz.test/stream"}
    ]);
    let (status, preview) = player
        .request(
            "POST",
            "/v1/favorites/import",
            t,
            Some(json!({"mode": "add", "preview": true, "favorites": theirs})),
        )
        .await;
    assert_eq!(status, 200, "{preview}");
    assert_eq!(
        (preview["added"].as_u64(), preview["kept"].as_u64()),
        (Some(1), Some(1))
    );
    assert_eq!(preview["can_undo"], false);
    let (_, list) = player.request("GET", "/v1/favorites", t, None).await;
    assert_eq!(names(&list), ["Jazz FM"]);

    let (status, added) = player
        .request(
            "POST",
            "/v1/favorites/import",
            t,
            Some(json!({"mode": "add", "favorites": theirs})),
        )
        .await;
    assert_eq!(status, 200, "{added}");
    assert_eq!(added["can_undo"], true);
    let (_, list) = player.request("GET", "/v1/favorites", t, None).await;
    assert_eq!(names(&list), ["Jazz FM", "Rock"]);
    let rock = &list["favorites"][1];
    assert_eq!(rock["provider_id"], "uuid-1");
    assert_eq!(rock["bitrate_kbps"], 128);
    // Plays never travel
    assert_eq!(rock["play_count"], 0);

    // Replace: their names and order
    let (status, replaced) = player
        .request(
            "POST",
            "/v1/favorites/import",
            t,
            Some(json!({"mode": "replace", "favorites": [theirs[1], {"name": "News", "url": "https://news.test/"}]})),
        )
        .await;
    assert_eq!(status, 200, "{replaced}");
    assert_eq!(
        (
            replaced["added"].as_u64(),
            replaced["updated"].as_u64(),
            replaced["removed"].as_u64()
        ),
        (Some(1), Some(1), Some(1))
    );
    let (_, list) = player.request("GET", "/v1/favorites", t, None).await;
    assert_eq!(names(&list), ["Jazz elsewhere", "News"]);

    let (status, undone) = player
        .request("POST", "/v1/favorites/import/undo", t, None)
        .await;
    assert_eq!(status, 200, "{undone}");
    assert_eq!(undone["count"], 2);
    let (_, list) = player.request("GET", "/v1/favorites", t, None).await;
    assert_eq!(names(&list), ["Jazz FM", "Rock"]);

    // A bad entry stops the whole list
    let (status, body) = player
        .request(
            "POST",
            "/v1/favorites/import",
            t,
            Some(json!({"mode": "replace", "favorites": [{"name": "A", "url": "https://a.test/"}, {"name": "B", "url": "ftp://b.test/"}]})),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(body["message"]
        .as_str()
        .unwrap()
        .starts_with("favorites[1]"));
    let (status, _) = player
        .request(
            "POST",
            "/v1/favorites/import",
            t,
            Some(json!({"mode": "merge", "favorites": []})),
        )
        .await;
    assert_eq!(status, 400);
    let (_, list) = player.request("GET", "/v1/favorites", t, None).await;
    assert_eq!(names(&list), ["Jazz FM", "Rock"]);

    // Not for unpaired phones
    let (status, _) = player
        .request(
            "POST",
            "/v1/favorites/import",
            None,
            Some(json!({"mode": "replace", "favorites": []})),
        )
        .await;
    assert_eq!(status, 401);
}

#[tokio::test]
async fn a_phone_sets_the_equalizer() {
    let player = Player::start();
    let token = player.pair("phone-1").await;
    let t = Some(token.as_str());

    let (status, eq) = player.request("GET", "/v1/eq", t, None).await;
    assert_eq!(status, 200, "{eq}");
    assert_eq!(eq["bands"][0], "40");
    assert_eq!(eq["max_db"], 12.0);
    assert_eq!(eq["presets"][0]["name"], "Flat");
    assert_eq!(eq["presets"][0]["group"], Value::Null);
    assert_eq!(eq["presets"][1]["group"], "Listening");

    let (status, _) = player
        .request(
            "PUT",
            "/v1/eq",
            t,
            Some(json!({"enabled": true, "preset": "Voice"})),
        )
        .await;
    assert_eq!(status, 204);
    // The player takes the commands up in its own time
    let state = player
        .eventually("/v1/state", t, |s| s["eq"]["preset"] == "Voice")
        .await;
    assert_eq!(state["eq"]["enabled"], true);

    // Gains past the faders' ends are held at them
    let (status, _) = player
        .request(
            "PUT",
            "/v1/eq",
            t,
            Some(json!({"gains": [20, 0, 0, 0, 0, 0, 0, 0, 0, -30], "preamp": -2})),
        )
        .await;
    assert_eq!(status, 204);
    let eq = player
        .eventually("/v1/eq", t, |e| e["preamp"] == -2.0)
        .await;
    assert_eq!(eq["preset"], Value::Null);
    assert_eq!(eq["gains"][0], 12.0);
    assert_eq!(eq["gains"][9], -12.0);
    assert_eq!(eq["preamp"], -2.0);

    for bad in [
        json!({"preset": "Voice", "gains": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0]}),
        json!({"preset": "Nope"}),
        json!({"gains": [0, 0]}),
    ] {
        let (status, body) = player.request("PUT", "/v1/eq", t, Some(bad)).await;
        assert_eq!(status, 400, "{body}");
    }
}

#[tokio::test]
async fn a_phone_sets_the_filters() {
    let player = Player::start();
    let token = player.pair("phone-1").await;
    let t = Some(token.as_str());

    let (status, filters) = player.request("GET", "/v1/filters", t, None).await;
    assert_eq!(status, 200, "{filters}");
    assert_eq!(filters["leveler"], true);
    assert_eq!(filters["level"], "normal");
    assert_eq!(filters.get("clip_guard"), None, "gone");
    assert_eq!(filters["hiss_reducer"], "off");
    assert_eq!(filters["crackle_filter"], "off");
    assert_eq!(filters["hum_filter"], true);
    assert_eq!(filters["rumble_filter"], true);
    assert_eq!(filters["smooth_switching"], true);
    // Nothing playing
    assert_eq!(filters["hum_hz"], Value::Null);
    assert_eq!(filters["station_gain_db"], Value::Null);
    assert_eq!(filters["learning"], false);

    let (status, _) = player
        .request(
            "PUT",
            "/v1/filters",
            t,
            Some(json!({
                "leveler": false,
                "level": "loud",
                "hiss_reducer": "strong",
                "crackle_filter": "light",
                "hum_filter": false,
                "rumble_filter": false,
                "smooth_switching": false
            })),
        )
        .await;
    assert_eq!(status, 204);
    // The state phones follow carries it too
    let state = player
        .eventually("/v1/state", t, |s| {
            s["filters"]["smooth_switching"] == false
        })
        .await;
    let f = &state["filters"];
    assert_eq!(f["leveler"], false);
    assert_eq!(f["level"], "loud");
    assert_eq!(f["hiss_reducer"], "strong");
    assert_eq!(f["crackle_filter"], "light");
    assert_eq!(f["hum_filter"], false);
    assert_eq!(f["rumble_filter"], false);

    for bad in [
        json!({"level": "LOUD"}),
        json!({"rumble_filter": "yes"}),
        json!({"hiss_reducer": "medium"}),
        json!({"crackle_filter": "heavy"}),
        json!({"hum_filter": 1}),
    ] {
        let (status, body) = player.request("PUT", "/v1/filters", t, Some(bad)).await;
        assert_eq!(status, 400, "{body}");
    }

    // Not for unpaired phones
    let (status, _) = player.request("GET", "/v1/filters", None, None).await;
    assert_eq!(status, 401);
}

#[tokio::test]
async fn a_phone_schedules_an_alarm_and_changes_it() {
    let player = Player::start();
    let token = player.pair("phone-1").await;
    let t = Some(token.as_str());
    let jazz = url_to_id("http://jazz.test/stream");

    let (status, entry) = player
        .request(
            "POST",
            "/v1/schedule",
            t,
            Some(json!({
                "action": "play", "start": "07:30", "days": ["weekdays"],
                "favorite_id": jazz, "end_after_minutes": 60, "volume": 40, "fade": true
            })),
        )
        .await;
    assert_eq!(status, 201, "{entry}");
    let id = entry["id"].as_u64().unwrap();
    assert_eq!(entry["enabled"], true);
    assert_eq!(entry["station"]["name"], "Jazz FM");
    assert_eq!(entry["days"], json!(["mon", "tue", "wed", "thu", "fri"]));
    assert_eq!(entry["end"], json!({"kind": "after", "minutes": 60}));
    assert_eq!(entry["volume"], 40);
    assert!(entry["next_label"].is_string());

    let (_, list) = player.request("GET", "/v1/schedule", t, None).await;
    assert_eq!(list["entries"].as_array().unwrap().len(), 1);

    // Switched off, then moved: it stays off
    let (status, _) = player
        .request(
            "PUT",
            &format!("/v1/schedule/{id}/enabled"),
            t,
            Some(json!({"enabled": false})),
        )
        .await;
    assert_eq!(status, 204);
    let (status, entry) = player
        .request(
            "PUT",
            &format!("/v1/schedule/{id}"),
            t,
            Some(json!({"action": "stop", "start": "23:00", "days": ["daily"]})),
        )
        .await;
    assert_eq!(status, 200, "{entry}");
    assert_eq!(entry["id"], id);
    assert_eq!(entry["enabled"], false);
    assert_eq!(entry["start"], "23:00");
    assert_eq!(entry["station"], Value::Null);

    let (status, body) = player
        .request(
            "POST",
            "/v1/schedule",
            t,
            Some(json!({"action": "play", "start": "25:00", "favorite_id": jazz})),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(
        body["message"],
        "start must be a time like 07:30, not \"25:00\""
    );
    let (status, body) = player
        .request(
            "POST",
            "/v1/schedule",
            t,
            Some(json!({"action": "play", "start": "07:00", "favorite_id": "nope"})),
        )
        .await;
    assert_eq!(status, 404);
    assert_eq!(body["code"], "no_favorite");

    let (status, _) = player
        .request("DELETE", &format!("/v1/schedule/{id}"), t, None)
        .await;
    assert_eq!(status, 204);
    let (status, body) = player
        .request(
            "PUT",
            "/v1/schedule/abc",
            t,
            Some(json!({"action": "stop", "start": "23:00"})),
        )
        .await;
    assert_eq!(status, 404);
    assert_eq!(body["code"], "no_entry");
}

#[tokio::test]
async fn a_phone_picks_the_accent() {
    let player = Player::start();
    let token = player.pair("phone-1").await;
    let t = Some(token.as_str());

    let (status, look) = player.request("GET", "/v1/appearance", t, None).await;
    assert_eq!(status, 200, "{look}");
    assert_eq!(look["accent"], "#f7931e");
    assert_eq!(look["default"], "#f7931e");
    assert_eq!(look["swatches"].as_array().unwrap().len(), 10);
    assert_eq!(
        look["swatches"][5],
        json!({"color": "#3584e4", "name": "Blue"})
    );

    let (status, _) = player
        .request(
            "PUT",
            "/v1/appearance",
            t,
            Some(json!({"accent": "#3584E4"})),
        )
        .await;
    assert_eq!(status, 204);
    let (_, state) = player.request("GET", "/v1/state", t, None).await;
    assert_eq!(state["accent"], "#3584e4");
    assert_eq!(player.accents.lock().unwrap().clone(), ["#3584e4"]);

    let (status, _) = player
        .request("PUT", "/v1/appearance", t, Some(json!({"accent": "blue"})))
        .await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn phones_change_the_recording_settings_but_not_the_folder() {
    let player = Player::start();
    let token = player.pair("phone-1").await;
    let t = Some(token.as_str());

    let (_, state) = player.request("GET", "/v1/state", t, None).await;
    assert_eq!(
        state["recording_settings"],
        json!({"format": "mp3", "bitrate": 0, "with_eq": false})
    );

    let (status, _) = player
        .request(
            "PUT",
            "/v1/recording-settings",
            t,
            Some(json!({"format": "opus", "bitrate": 192})),
        )
        .await;
    assert_eq!(status, 204);
    let (status, _) = player
        .request(
            "PUT",
            "/v1/recording-settings",
            t,
            Some(json!({"with_eq": true})),
        )
        .await;
    assert_eq!(status, 204);
    let (_, state) = player.request("GET", "/v1/state", t, None).await;
    assert_eq!(
        state["recording_settings"],
        json!({"format": "opus", "bitrate": 192, "with_eq": true})
    );
    {
        let setup = &player.state.lock().unwrap().recording_setup;
        assert_eq!(setup.format, radiotrope::audio::RecordingFormat::Opus);
        assert_eq!(setup.bitrate, Some(192));
        assert!(setup.with_eq);
    }
    assert_eq!(
        player.recording_changes.lock().unwrap().clone(),
        [
            RecordingSettingsChange {
                format: Some(radiotrope_app::data::settings::RecordingFormat::Opus),
                bitrate: Some(Some(192)),
                with_eq: None,
            },
            RecordingSettingsChange {
                with_eq: Some(true),
                ..Default::default()
            },
        ]
    );

    // Auto is 0
    let (status, _) = player
        .request(
            "PUT",
            "/v1/recording-settings",
            t,
            Some(json!({"bitrate": 0})),
        )
        .await;
    assert_eq!(status, 204);
    assert_eq!(player.state.lock().unwrap().recording_setup.bitrate, None);

    for bad in [
        json!({"format": "flac"}),
        json!({"bitrate": 100}),
        json!({"folder": "/tmp"}),
    ] {
        let (status, body) = player
            .request("PUT", "/v1/recording-settings", t, Some(bad.clone()))
            .await;
        assert_eq!(status, 400, "{bad} gave {body}");
    }
    assert_eq!(player.state.lock().unwrap().recording_setup.dir, None);
    assert_eq!(player.recording_changes.lock().unwrap().len(), 3);

    let (status, _) = player
        .request(
            "PUT",
            "/v1/recording-settings",
            None,
            Some(json!({"format": "wav"})),
        )
        .await;
    assert_eq!(status, 401);
}

#[tokio::test]
async fn timers_recording_and_search_check_what_they_are_given() {
    let player = Player::start();
    let token = player.pair("phone-1").await;
    let t = Some(token.as_str());

    let (status, _) = player
        .request("PUT", "/v1/sleep-timer", t, Some(json!({"minutes": 30})))
        .await;
    assert_eq!(status, 204);
    let (status, _) = player
        .request("PUT", "/v1/sleep-timer", t, Some(json!({"minutes": 5000})))
        .await;
    assert_eq!(status, 400);

    let (status, body) = player.request("POST", "/v1/recording", t, None).await;
    assert_eq!(status, 422);
    assert_eq!(body["message"], "Nothing is playing; start a station first");
    let (status, body) = player.request("DELETE", "/v1/recording", t, None).await;
    assert_eq!(status, 200);
    assert_eq!(body["result"], "not_recording");

    let (status, body) = player
        .request("GET", "/v1/search?order=loud", t, None)
        .await;
    assert_eq!(status, 400, "{body}");
    let (status, _) = player.request("GET", "/v1/categories/mood", t, None).await;
    assert_eq!(status, 404);
}

/// A phone's side of a WebRTC call, on this computer: offers to receive
/// audio and keeps the Opus packets that arrive, with their RTP time
struct PhoneCall {
    rtc: str0m::Rtc,
    socket: std::net::UdpSocket,
    pending: str0m::change::SdpPendingOffer,
}

impl PhoneCall {
    fn offer() -> (Self, String) {
        use str0m::media::{Direction, MediaKind};
        // Like Android's WebRTC: Opus, and RED offered with it
        let mut rtc = str0m::RtcConfig::new()
            .clear_codecs()
            .enable_opus(true, true)
            .build(Instant::now());
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let candidate = str0m::Candidate::host(socket.local_addr().unwrap(), "udp").unwrap();
        rtc.add_local_candidate(candidate);
        let mut change = rtc.sdp_api();
        change.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
        let (offer, pending) = change.apply().unwrap();
        (
            Self {
                rtc,
                socket,
                pending,
            },
            offer.to_sdp_string(),
        )
    }

    /// Take the player's answer and run the call for `time`; the Opus
    /// packets that came (RTP time at 48 kHz, payload), and whether the
    /// player hung up
    fn run(mut self, answer: &str, time: Duration) -> (Vec<(u64, Vec<u8>)>, bool) {
        use str0m::{Event, IceConnectionState, Input, Output};
        let answer = str0m::change::SdpAnswer::from_sdp_string(answer).unwrap();
        self.rtc
            .sdp_api()
            .accept_answer(self.pending, answer)
            .unwrap();
        let local = self.socket.local_addr().unwrap();
        let end = Instant::now() + time;
        let mut packets = Vec::new();
        let mut buf = vec![0; 2000];
        while Instant::now() < end {
            let timeout = loop {
                match self.rtc.poll_output().unwrap() {
                    Output::Timeout(t) => break t,
                    Output::Transmit(t) => {
                        self.socket.send_to(&t.contents, t.destination).unwrap();
                    }
                    Output::Event(Event::MediaData(data)) => {
                        packets.push((data.time.numer(), data.data.to_vec()))
                    }
                    Output::Event(Event::IceConnectionStateChange(
                        IceConnectionState::Disconnected,
                    )) => return (packets, true),
                    Output::Event(_) => {}
                }
            };
            if !self.rtc.is_alive() {
                return (packets, true);
            }
            let wait = timeout
                .saturating_duration_since(Instant::now())
                .clamp(Duration::from_millis(1), Duration::from_millis(20));
            self.socket.set_read_timeout(Some(wait)).unwrap();
            buf.resize(2000, 0);
            let input = match self.socket.recv_from(&mut buf) {
                Ok((n, source)) => {
                    buf.truncate(n);
                    Input::Receive(
                        Instant::now(),
                        str0m::net::Receive {
                            proto: str0m::net::Protocol::Udp,
                            source,
                            destination: local,
                            contents: buf.as_slice().try_into().unwrap(),
                        },
                    )
                }
                Err(_) => Input::Timeout(Instant::now()),
            };
            self.rtc.handle_input(input).unwrap();
        }
        (packets, false)
    }
}

#[tokio::test]
async fn a_paired_phone_listens_over_webrtc_and_hangs_up() {
    let player = Player::start();
    player.state.lock().unwrap().listen = Some(radiotrope::audio::Listen::new());
    let token = player.pair("phone-1").await;
    let (phone, offer) = PhoneCall::offer();

    // Only with a token
    let body = json!({ "sdp": offer });
    let (status, _) = player
        .request("POST", "/v1/listen/webrtc", None, Some(body.clone()))
        .await;
    assert_eq!(status, 401);

    let (status, answer) = player
        .request("POST", "/v1/listen/webrtc", Some(&token), Some(body))
        .await;
    assert_eq!(status, 200, "{answer}");
    let sdp = answer["sdp"].as_str().unwrap().to_string();
    assert!(sdp.contains("opus/48000/2"), "{sdp}");
    // The player takes the phone up on redundancy
    assert!(sdp.contains("red/48000/2"), "{sdp}");
    let call = answer["call"].as_str().unwrap().to_string();

    // Silence comes while nothing plays: 50 packets a second. The call
    // setup takes most of a second on slow CI machines (Windows), so the
    // phone stays on long enough for 40 to arrive after it
    let calling = std::thread::spawn(move || phone.run(&sdp, Duration::from_secs(3)));
    let (_, state) = player.request("GET", "/v1/state", Some(&token), None).await;
    assert_eq!(state["listeners"], json!(["Pixel"]));
    assert!(super::webrtc::listening(&player.shared.calls()).contains("phone-1"));
    let (packets, hung_up) = calling.join().unwrap();
    assert!(!hung_up);
    assert!(packets.len() >= 40, "only {} packets", packets.len());
    // Each one a stereo Opus packet
    assert!(packets
        .iter()
        .all(|(_, p)| !p.is_empty() && p[0] & 0b100 != 0));
    // 20 ms apart in RTP time (960 at 48 kHz), none skipped or repeated
    assert!(
        packets.windows(2).all(|w| w[1].0 == w[0].0 + 960),
        "{:?}",
        packets.iter().map(|(t, _)| t).collect::<Vec<_>>()
    );

    // Hanging up ends the call (another phone can't)
    let (status, _) = player
        .request(
            "DELETE",
            &format!("/v1/listen/webrtc/{call}"),
            Some(&token),
            None,
        )
        .await;
    assert_eq!(status, 204);
    let started = Instant::now();
    loop {
        let (_, state) = player.request("GET", "/v1/state", Some(&token), None).await;
        if state["listeners"] == json!([]) {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(5), "{state}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (status, _) = player
        .request(
            "DELETE",
            &format!("/v1/listen/webrtc/{call}"),
            Some(&token),
            None,
        )
        .await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn a_broken_offer_is_refused() {
    let player = Player::start();
    player.state.lock().unwrap().listen = Some(radiotrope::audio::Listen::new());
    let token = player.pair("phone-1").await;
    let (status, body) = player
        .request(
            "POST",
            "/v1/listen/webrtc",
            Some(&token),
            Some(json!({ "sdp": "v=0\r\nnot an offer" })),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["code"], "bad_offer");
    // Nobody joined the listeners
    let (_, state) = player.request("GET", "/v1/state", Some(&token), None).await;
    assert_eq!(state["listeners"], json!([]));
}

#[tokio::test]
async fn listening_needs_the_audio_engine() {
    let player = Player::start();
    let token = player.pair("phone-1").await;
    let (_, offer) = PhoneCall::offer();
    let (status, body) = player
        .request(
            "POST",
            "/v1/listen/webrtc",
            Some(&token),
            Some(json!({ "sdp": offer })),
        )
        .await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["code"], "no_audio");
}

#[tokio::test]
async fn unpairing_ends_the_phone_s_call() {
    let player = Player::start();
    let listen = radiotrope::audio::Listen::new();
    player.state.lock().unwrap().listen = Some(listen.clone());
    let token = player.pair("phone-1").await;
    let (phone, offer) = PhoneCall::offer();
    let (status, answer) = player
        .request(
            "POST",
            "/v1/listen/webrtc",
            Some(&token),
            Some(json!({ "sdp": offer })),
        )
        .await;
    assert_eq!(status, 200, "{answer}");
    let sdp = answer["sdp"].as_str().unwrap().to_string();
    let calling = std::thread::spawn(move || phone.run(&sdp, Duration::from_secs(8)));
    assert_eq!(listen.listeners(), 1);

    let (status, _) = player
        .request("DELETE", "/v1/pair", Some(&token), None)
        .await;
    assert_eq!(status, 204);
    let started = Instant::now();
    while listen.listeners() > 0 {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "still listening after unpairing"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(calling);
}

#[tokio::test]
async fn the_old_http_stream_is_gone() {
    let player = Player::start();
    player.state.lock().unwrap().listen = Some(radiotrope::audio::Listen::new());
    let token = player.pair("phone-1").await;
    let (status, _) = player
        .request("POST", "/v1/listen", Some(&token), None)
        .await;
    assert_eq!(status, 404);
    let (status, _) = player
        .request("GET", "/v1/listen/stream?t=1234", Some(&token), None)
        .await;
    assert_eq!(status, 404);
}

/// A file in the recording folder, last written a minute ago
fn old_recording(path: &std::path::Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
        .unwrap();
}

#[tokio::test]
async fn recordings_are_shared_only_when_the_user_says() {
    let player = Player::start();
    let token = player.pair("phone-1").await;
    let folder = player.dir.join("rec");
    std::fs::create_dir_all(&folder).unwrap();
    old_recording(
        &folder.join("Jazz FM - 2026-10-08 20-15-03.mp3"),
        b"0123456789",
    );
    player.state.lock().unwrap().recording_setup.dir = Some(folder);

    let (status, body) = player
        .request("GET", "/v1/recordings", Some(&token), None)
        .await;
    assert_eq!(status, 403);
    assert_eq!(body["code"], "recordings_off");
    let (_, state) = player.request("GET", "/v1/state", Some(&token), None).await;
    assert_eq!(state["recordings_shared"], false);

    player.shared.recordings.set_on(true);
    let (_, state) = player.request("GET", "/v1/state", Some(&token), None).await;
    assert_eq!(state["recordings_shared"], true);
    let (status, list) = player
        .request("GET", "/v1/recordings", Some(&token), None)
        .await;
    assert_eq!(status, 200, "{list}");
    assert_eq!(list["recordings"][0]["size"], 10);
    // A phone that isn't paired sees nothing
    let (status, _) = player.request("GET", "/v1/recordings", None, None).await;
    assert_eq!(status, 401);
}

#[tokio::test]
async fn a_phone_downloads_and_deletes_a_recording() {
    let player = Player::start();
    let token = player.pair("phone-1").await;
    let auth = format!("Authorization: Bearer {token}\r\n");
    let folder = player.dir.join("rec");
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("Jazz FM - 2026-10-08 20-15-03.mp3");
    old_recording(&file, b"0123456789");
    old_recording(&folder.join("notes.txt"), b"private");
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        player.dir.join("remote.json"),
        folder.join("Rock - 2026-10-08 20-15-03.mp3"),
    )
    .unwrap();
    player.state.lock().unwrap().recording_setup.dir = Some(folder.clone());
    player.shared.recordings.set_on(true);

    let (_, list) = player
        .request("GET", "/v1/recordings", Some(&token), None)
        .await;
    let recordings = list["recordings"].as_array().unwrap();
    assert_eq!(recordings.len(), 1, "only the recording: {list}");
    assert_eq!(recordings[0]["name"], "Jazz FM - 2026-10-08 20-15-03.mp3");
    assert_eq!(recordings[0]["format"], "mp3");
    assert_eq!(recordings[0]["recording"], false);
    let id = recordings[0]["id"].as_str().unwrap().to_string();
    let path = format!("/v1/recordings/{id}");

    // The whole file
    let (status, head, body) = player.request_raw("GET", &path, &auth).await;
    assert_eq!(status, 200, "{head}");
    assert_eq!(body, b"0123456789");
    assert_eq!(header_value(&head, "content-type").unwrap(), "audio/mpeg");
    assert!(header_value(&head, "content-disposition")
        .unwrap()
        .ends_with("Jazz%20FM%20-%202026-10-08%2020-15-03.mp3"));
    let etag = header_value(&head, "etag").unwrap();
    assert_eq!(recordings[0]["etag"], etag.as_str());

    // The rest after an interrupted download
    let headers = format!("{auth}Range: bytes=4-\r\nIf-Match: {etag}\r\n");
    let (status, head, body) = player.request_raw("GET", &path, &headers).await;
    assert_eq!(status, 206, "{head}");
    assert_eq!(body, b"456789");
    assert_eq!(
        header_value(&head, "content-range").unwrap(),
        "bytes 4-9/10"
    );
    let headers = format!("{auth}Range: bytes=20-\r\n");
    assert_eq!(player.request_raw("GET", &path, &headers).await.0, 416);
    let headers = format!("{auth}If-Match: \"other\"\r\n");
    assert_eq!(player.request_raw("GET", &path, &headers).await.0, 412);
    // Ids are only what the player gave
    let (status, _, _) = player
        .request_raw("GET", "/v1/recordings/..%2Fremote.json", &auth)
        .await;
    assert_eq!(status, 404);

    // Being recorded: neither download nor delete
    player.state.lock().unwrap().recording = Some(crate::app::state::RecordingProgress {
        path: file.clone(),
        duration: Duration::from_secs(1),
        bytes: 10,
    });
    let (_, list) = player
        .request("GET", "/v1/recordings", Some(&token), None)
        .await;
    assert_eq!(list["recordings"][0]["recording"], true);
    assert_eq!(player.request_raw("GET", &path, &auth).await.0, 409);
    let headers = format!("{auth}If-Match: {etag}\r\n");
    assert_eq!(player.request_raw("DELETE", &path, &headers).await.0, 409);
    player.state.lock().unwrap().recording = None;

    // Deleting needs the ETag the phone saw
    assert_eq!(player.request_raw("DELETE", &path, &auth).await.0, 428);
    let (status, head, _) = player.request_raw("DELETE", &path, &headers).await;
    assert_eq!(status, 204, "{head}");
    assert!(!file.exists());
    assert!(folder.join("notes.txt").exists());
    assert_eq!(player.request_raw("GET", &path, &auth).await.0, 404);
}

/// A player sharing `folder` with a paired phone; the phone's token
async fn sharing(player: &Player, folder: &std::path::Path) -> String {
    let token = player.pair("phone-1").await;
    std::fs::create_dir_all(folder).unwrap();
    player.state.lock().unwrap().recording_setup.dir = Some(folder.to_path_buf());
    player.shared.recordings.set_on(true);
    token
}

/// A recording of `size` bytes written a minute ago
fn large_recording(path: &std::path::Path, size: u64) {
    let file = std::fs::File::create(path).unwrap();
    file.set_len(size).unwrap();
    file.set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
        .unwrap();
}

/// Ask for `path` and read the answer's first bytes; the connection and
/// what was read so far
async fn start_download(player: &Player, path: &str, token: &str) -> (Conn, usize) {
    let mut stream = player.connect().await;
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 16 * 1024];
    let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
        .await
        .expect("no answer within 5 s")
        .unwrap();
    assert!(
        String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"),
        "the download starts"
    );
    (stream, n)
}

/// Read until the player ends the answer; how much came
async fn read_to_close(stream: &mut Conn) -> usize {
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0;
    loop {
        let read = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut buf))
            .await
            .expect("the player never ended the answer");
        match read {
            Ok(0) | Err(_) => return total,
            Ok(n) => total += n,
        }
    }
}

async fn recording_id(player: &Player, token: &str) -> (String, String) {
    let (_, list) = player
        .request("GET", "/v1/recordings", Some(token), None)
        .await;
    let first = &list["recordings"][0];
    (
        first["id"].as_str().expect("a recording").to_string(),
        first["etag"].as_str().unwrap().to_string(),
    )
}

#[tokio::test]
async fn a_new_pairing_gives_no_more_guesses_at_the_code() {
    let player = Player::start();
    let mut guesses = 0;
    let mut locked = false;
    // Two guesses at each code, then ask for a new one before it is used up
    'guessing: for _ in 0..50 {
        let (status, started) = player
            .request(
                "POST",
                "/v1/pair",
                None,
                Some(json!({"device_id": "guesser", "device_name": "Pixel"})),
            )
            .await;
        if status == 423 {
            locked = true;
            break;
        }
        assert_eq!(status, 202, "{started}");
        let id = started["pairing_id"].as_str().unwrap().to_string();
        for _ in 0..2 {
            let wrong = format!(
                "{:04}",
                (player.shown_code().parse::<u32>().unwrap() + 1) % 10_000
            );
            let (status, body) = player
                .request(
                    "POST",
                    &format!("/v1/pair/{id}/code"),
                    None,
                    Some(json!({ "code": wrong })),
                )
                .await;
            guesses += 1;
            if status == 423 {
                assert_eq!(body["code"], "pairing_locked");
                locked = true;
                break 'guessing;
            }
            assert_eq!(status, 403, "{body}");
        }
    }
    assert!(locked, "{guesses} guesses and pairing still goes on");
    assert_eq!(guesses, super::pairing::MAX_WRONG_GUESSES);
    // No code is shown anymore, and no new pairing starts
    assert!(player
        .shared
        .pairing
        .lock()
        .unwrap()
        .shown(Instant::now())
        .is_none());
    let (status, _) = player
        .request(
            "POST",
            "/v1/pair",
            None,
            Some(json!({"device_id": "other", "device_name": "Pixel"})),
        )
        .await;
    assert_eq!(status, 423);
    // Until the user opens the dialog
    player.shared.pairing.lock().unwrap().unlock();
    player.pair("phone-1").await;
}

#[tokio::test]
async fn ids_that_are_paths_reach_no_file() {
    let player = Player::start();
    let folder = player.dir.join("rec");
    let token = sharing(&player, &folder).await;
    let auth = format!("Authorization: Bearer {token}\r\n");
    old_recording(
        &folder.join("Jazz FM - 2026-10-08 20-15-03.mp3"),
        b"0123456789",
    );
    // Beside the folder, and in a folder inside it
    let outside = player.dir.join("Rock - 2026-10-08 20-15-03.mp3");
    old_recording(&outside, b"private");
    std::fs::create_dir_all(folder.join("sub")).unwrap();
    let inside = folder.join("sub").join("Pop - 2026-10-08 20-15-03.mp3");
    old_recording(&inside, b"private");
    let (_, etag) = recording_id(&player, &token).await;
    let delete = format!("{auth}If-Match: {etag}\r\n");
    let any = format!("{auth}If-Match: *\r\n");

    let absolute = outside
        .to_string_lossy()
        .replace('\\', "%5C")
        .replace(['/', ' ', ':'], "%2F");
    let long = "a".repeat(4000);
    let ids = [
        "..",
        ".",
        "%2e%2e",
        "%2E%2E%2Fremote.json",
        "..%2fremote.json",
        "..%5cremote.json",
        "..%2FRock%20-%202026-10-08%2020-15-03.mp3",
        "sub%2FPop%20-%202026-10-08%2020-15-03.mp3",
        "Jazz%20FM%20-%202026-10-08%2020-15-03.mp3",
        "Jazz%20FM%20-%202026-10-08%2020-15-03.mp3%00",
        "%00",
        "remote.json%00.mp3",
        "%c0%ae%c0%ae%c0%afremote.json",
        "%ef%bc%8e%ef%bc%8e%ef%bc%8fremote.json",
        "CON",
        "NUL.mp3",
        "Jazz%20FM%20-%202026-10-08%2020-15-03.mp3::$DATA",
        absolute.as_str(),
        long.as_str(),
    ];
    for id in ids {
        let path = format!("/v1/recordings/{id}");
        let (status, head, body) = player.request_raw("GET", &path, &auth).await;
        assert_eq!(status, 404, "GET {id}: {head}");
        assert!(!String::from_utf8_lossy(&body).contains("private"));
        for headers in [&delete, &any] {
            let (status, head, _) = player.request_raw("DELETE", &path, headers).await;
            assert_eq!(status, 404, "DELETE {id}: {head}");
        }
    }
    // Deeper paths are no request at all
    for path in [
        "/v1/recordings/../remote.json",
        "/v1/recordings/sub/Pop%20-%202026-10-08%2020-15-03.mp3",
        "/v1/recordings//etc/passwd",
    ] {
        assert_eq!(
            player.request_raw("GET", path, &auth).await.0,
            404,
            "{path}"
        );
        assert_eq!(
            player.request_raw("DELETE", path, &delete).await.0,
            404,
            "{path}"
        );
    }
    assert!(outside.exists() && inside.exists());
    assert!(folder.join("Jazz FM - 2026-10-08 20-15-03.mp3").exists());
    assert!(player.dir.join("remote.json").exists());
}

#[tokio::test]
async fn only_recordings_are_reached_whatever_the_folder_holds() {
    let player = Player::start();
    // The folder is one with other things in it (a home folder, say)
    let folder = player.dir.clone();
    let token = sharing(&player, &folder).await;
    let auth = format!("Authorization: Bearer {token}\r\n");
    old_recording(&folder.join("notes.txt"), b"private");
    old_recording(&folder.join("song.mp3"), b"private");
    old_recording(
        &folder.join("Jazz FM - 2026-10-08 20-15-03.flac"),
        b"private",
    );
    // One being written, under its temporary name, and one left by a crash
    old_recording(
        &folder.join(".Jazz FM - 2026-10-08 20-15-03.mp3.part"),
        b"half",
    );
    old_recording(
        &folder.join("Jazz FM - 2026-10-08 20-15-03.mp3.part"),
        b"half",
    );
    std::fs::create_dir_all(folder.join("Rock - 2026-10-08 20-15-03.mp3")).unwrap();

    let (status, list) = player
        .request("GET", "/v1/recordings", Some(&token), None)
        .await;
    assert_eq!(status, 200, "{list}");
    assert_eq!(
        list["recordings"],
        json!([]),
        "none of these is a recording"
    );

    // Nor by the ids such names would have
    let delete = format!("{auth}If-Match: *\r\n");
    for name in [
        "notes.txt",
        "remote.json",
        "favorites.json",
        "song.mp3",
        ".Jazz FM - 2026-10-08 20-15-03.mp3.part",
        "Jazz FM - 2026-10-08 20-15-03.mp3.part",
        "Rock - 2026-10-08 20-15-03.mp3",
    ] {
        let path = format!("/v1/recordings/{}", player.shared.recordings.id(name));
        assert_eq!(
            player.request_raw("GET", &path, &auth).await.0,
            404,
            "{name}"
        );
        assert_eq!(
            player.request_raw("DELETE", &path, &delete).await.0,
            404,
            "{name}"
        );
        assert!(folder.join(name).exists(), "{name}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_put_in_place_of_a_recording_is_not_followed() {
    let player = Player::start();
    let folder = player.dir.join("rec");
    let token = sharing(&player, &folder).await;
    let auth = format!("Authorization: Bearer {token}\r\n");
    let file = folder.join("Jazz FM - 2026-10-08 20-15-03.mp3");
    old_recording(&file, b"0123456789");
    let secret = player.dir.join("secret.txt");
    old_recording(&secret, b"private!!!");
    let (id, etag) = recording_id(&player, &token).await;
    let path = format!("/v1/recordings/{id}");

    // After the phone listed it, the file becomes a link out of the folder
    // (to a file of the same size and age)
    std::fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(&secret, &file).unwrap();
    let (status, _, body) = player.request_raw("GET", &path, &auth).await;
    assert_eq!(status, 404);
    assert!(!String::from_utf8_lossy(&body).contains("private"));
    let headers = format!("{auth}If-Match: {etag}\r\n");
    assert_eq!(player.request_raw("DELETE", &path, &headers).await.0, 404);
    assert!(secret.exists(), "what the link points to stays");
    assert!(
        std::fs::symlink_metadata(&file).is_ok(),
        "and so does the link: it is no recording"
    );

    // A link to a folder outside, in the folder: nothing in it is listed
    std::fs::remove_file(&file).unwrap();
    let elsewhere = player.dir.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    old_recording(&elsewhere.join("Pop - 2026-10-08 20-15-03.mp3"), b"private");
    std::os::unix::fs::symlink(&elsewhere, folder.join("Pop - 2026-10-08 20-15-03.mp3")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, folder.join("link")).unwrap();
    let (_, list) = player
        .request("GET", "/v1/recordings", Some(&token), None)
        .await;
    assert_eq!(list["recordings"], json!([]));

    // A second name (hard link) for a file is a file of its own: deleting
    // it leaves the other name's file as it was
    let twin = folder.join("Twin - 2026-10-08 20-15-03.mp3");
    std::fs::hard_link(&secret, &twin).unwrap();
    let (id, etag) = recording_id(&player, &token).await;
    let headers = format!("{auth}If-Match: {etag}\r\n");
    let path = format!("/v1/recordings/{id}");
    assert_eq!(player.request_raw("DELETE", &path, &headers).await.0, 204);
    assert!(!twin.exists());
    assert_eq!(std::fs::read(&secret).unwrap(), b"private!!!");
}

#[tokio::test]
async fn a_recording_changed_since_it_was_listed_is_not_deleted() {
    let player = Player::start();
    let folder = player.dir.join("rec");
    let token = sharing(&player, &folder).await;
    let auth = format!("Authorization: Bearer {token}\r\n");
    let file = folder.join("Jazz FM - 2026-10-08 20-15-03.mp3");
    old_recording(&file, b"0123456789");
    let (id, etag) = recording_id(&player, &token).await;
    let path = format!("/v1/recordings/{id}");
    let headers = format!("{auth}If-Match: {etag}\r\n");

    // Another file took the name
    old_recording(&file, b"another recording");
    assert_eq!(player.request_raw("DELETE", &path, &headers).await.0, 412);
    assert_eq!(player.request_raw("GET", &path, &headers).await.0, 412);
    // "Any" is no ETag
    let any = format!("{auth}If-Match: *\r\n");
    assert_eq!(player.request_raw("DELETE", &path, &any).await.0, 412);
    // Written to right now (recorded by another Radiotrope, say)
    std::fs::write(&file, b"still going").unwrap();
    let (_, etag) = recording_id(&player, &token).await;
    let headers = format!("{auth}If-Match: {etag}\r\n");
    assert_eq!(player.request_raw("DELETE", &path, &headers).await.0, 409);
    assert_eq!(player.request_raw("GET", &path, &auth).await.0, 409);
    assert!(file.exists());
}

#[tokio::test]
async fn sharing_turned_off_refuses_every_recordings_request() {
    let player = Player::start();
    let folder = player.dir.join("rec");
    let token = sharing(&player, &folder).await;
    let auth = format!("Authorization: Bearer {token}\r\n");
    let file = folder.join("Jazz FM - 2026-10-08 20-15-03.mp3");
    large_recording(&file, 64 * 1024 * 1024);
    let (id, etag) = recording_id(&player, &token).await;
    let path = format!("/v1/recordings/{id}");

    // A download is on its way when the user turns sharing off
    let (mut stream, _) = start_download(&player, &path, &token).await;
    player.shared.recordings.set_on(false);
    let got = read_to_close(&mut stream).await;
    assert!(
        got < 48 * 1024 * 1024,
        "the download went on after sharing was turned off: {got} bytes"
    );

    let (status, body) = player
        .request("GET", "/v1/recordings", Some(&token), None)
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (403, Some("recordings_off"))
    );
    assert_eq!(player.request_raw("GET", &path, &auth).await.0, 403);
    let headers = format!("{auth}If-Match: {etag}\r\n");
    assert_eq!(player.request_raw("DELETE", &path, &headers).await.0, 403);
    assert_eq!(player.request_raw("DELETE", &path, &auth).await.0, 403);
    assert!(file.exists());
}

#[tokio::test]
async fn a_removed_phone_loses_its_download_its_events_and_its_token() {
    let player = Player::start();
    let folder = player.dir.join("rec");
    let token = sharing(&player, &folder).await;
    let auth = format!("Authorization: Bearer {token}\r\n");
    let file = folder.join("Jazz FM - 2026-10-08 20-15-03.mp3");
    large_recording(&file, 64 * 1024 * 1024);
    let (id, etag) = recording_id(&player, &token).await;
    let path = format!("/v1/recordings/{id}");

    let (mut download, _) = start_download(&player, &path, &token).await;
    let mut events = player.connect().await;
    let request = format!(
        "GET /v1/events HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\
         Connection: close\r\n\r\n"
    );
    events.write_all(request.as_bytes()).await.unwrap();
    let mut buf = [0u8; 4096];
    let n = events.read(&mut buf).await.unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"));

    // The user removes the phone in the Remote Control dialog
    assert!(player.shared.store.lock().unwrap().remove("phone-1"));

    let got = read_to_close(&mut download).await;
    assert!(
        got < 48 * 1024 * 1024,
        "the download went on for a removed phone: {got} bytes"
    );
    // The event stream ends rather than telling on
    read_to_close(&mut events).await;

    let (status, _) = player
        .request("GET", "/v1/recordings", Some(&token), None)
        .await;
    assert_eq!(status, 401);
    assert_eq!(player.request_raw("GET", &path, &auth).await.0, 401);
    let headers = format!("{auth}If-Match: {etag}\r\n");
    assert_eq!(player.request_raw("DELETE", &path, &headers).await.0, 401);
    assert!(file.exists());
}

#[tokio::test]
async fn pairing_again_ends_what_the_old_token_started() {
    let player = Player::start();
    let folder = player.dir.join("rec");
    let old = sharing(&player, &folder).await;
    large_recording(
        &folder.join("Jazz FM - 2026-10-08 20-15-03.mp3"),
        64 * 1024 * 1024,
    );
    let (id, _) = recording_id(&player, &old).await;
    let path = format!("/v1/recordings/{id}");
    let (mut download, _) = start_download(&player, &path, &old).await;

    // The same phone id pairs again: a new token, the old one is over
    let new = player.pair("phone-1").await;
    let got = read_to_close(&mut download).await;
    assert!(
        got < 48 * 1024 * 1024,
        "{got} bytes with a token that ended"
    );
    let (status, _) = player.request("GET", "/v1/state", Some(&old), None).await;
    assert_eq!(status, 401);
    let (status, _) = player.request("GET", "/v1/state", Some(&new), None).await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn a_download_nobody_takes_gives_up_its_place() {
    let player = Player::start();
    let folder = player.dir.join("rec");
    let token = sharing(&player, &folder).await;
    let auth = format!("Authorization: Bearer {token}\r\n");
    large_recording(
        &folder.join("Jazz FM - 2026-10-08 20-15-03.mp3"),
        64 * 1024 * 1024,
    );
    let (id, _) = recording_id(&player, &token).await;
    let path = format!("/v1/recordings/{id}");

    // The phone asks, then reads nothing more
    let (stalled, _) = start_download(&player, &path, &token).await;
    // One at a time for a phone
    let headers = format!("{auth}Range: bytes=0-9\r\n");
    assert_eq!(player.request_raw("GET", &path, &headers).await.0, 429);
    // The stalled one ends by itself, and the phone can download again
    let started = Instant::now();
    loop {
        let (status, _, body) = player.request_raw("GET", &path, &headers).await;
        if status == 206 {
            assert_eq!(body.len(), 10);
            break;
        }
        assert_eq!(status, 429);
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "the stalled download keeps its place"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    drop(stalled);
}

#[tokio::test]
async fn web_pages_get_no_recordings_and_no_way_in() {
    let player = Player::start();
    let folder = player.dir.join("rec");
    let token = sharing(&player, &folder).await;
    old_recording(
        &folder.join("Jazz FM - 2026-10-08 20-15-03.mp3"),
        b"0123456789",
    );
    let (id, etag) = recording_id(&player, &token).await;
    let path = format!("/v1/recordings/{id}");
    // A page in a browser on the network, even one that got hold of a token
    let page = format!(
        "Authorization: Bearer {token}\r\nOrigin: http://evil.example\r\nIf-Match: {etag}\r\n"
    );
    for method in ["GET", "DELETE", "OPTIONS"] {
        let (status, head, _) = player.request_raw(method, &path, &page).await;
        assert_eq!(status, 403, "{method}: {head}");
        assert!(
            !head.to_ascii_lowercase().contains("access-control-"),
            "no page is ever allowed: {head}"
        );
    }
    // The token is the only way in: a cookie is nothing
    let cookie = format!("Cookie: token={token}; Authorization=Bearer {token}\r\n");
    assert_eq!(player.request_raw("GET", &path, &cookie).await.0, 401);
    // and the answers set none
    let auth = format!("Authorization: Bearer {token}\r\n");
    let (status, head, _) = player.request_raw("GET", &path, &auth).await;
    assert_eq!(status, 200);
    let head = head.to_ascii_lowercase();
    assert!(!head.contains("set-cookie"));
    assert_eq!(
        header_value(&head, "x-content-type-options").unwrap(),
        "nosniff"
    );
    assert_eq!(header_value(&head, "cache-control").unwrap(), "no-store");
}

#[tokio::test]
async fn stats_are_blank_with_nothing_playing() {
    let player = Player::start();
    let token = player.pair("phone-1").await;
    let t = Some(token.as_str());

    let (status, stats) = player.request("GET", "/v1/stats", t, None).await;
    assert_eq!(status, 200, "{stats}");
    assert_eq!(stats["health"], "stopped");
    assert_eq!(stats["codec"], Value::Null);
    assert_eq!(stats["buffer_bytes"], Value::Null);

    let (status, _) = player.request("GET", "/v1/stats", None, None).await;
    assert_eq!(status, 401);
}

/// The names of an object's fields, sorted
fn fields(value: &Value) -> Vec<String> {
    let mut names: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
    names.sort();
    names
}

fn sorted(names: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
    names.sort();
    names
}

/// A found station's fields: those from before, and streams
const STATION_FIELDS: [&str; 13] = [
    "id",
    "name",
    "url",
    "country",
    "language",
    "genres",
    "codec",
    "bitrate_kbps",
    "homepage",
    "logo_url",
    "logo",
    "favorite_id",
    // New
    "streams",
];

#[tokio::test]
async fn a_search_lists_every_stream_and_the_total() {
    let player = Player::with_directory();
    let token = player.pair("phone-1").await;
    let t = Some(token.as_str());

    // A request as old phones send it: the same fields, plus the new ones
    let (status, body) = player
        .request("GET", "/v1/search?q=swing&order=popular", t, None)
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(fields(&body), sorted(&["stations", "has_more", "total"]));
    assert_eq!(body["has_more"], true);
    assert_eq!(body["total"], 1234);
    let swing = &body["stations"][0];
    assert_eq!(fields(swing), sorted(&STATION_FIELDS));
    assert_eq!(swing["url"], SWING[0]);
    assert_eq!(swing["codec"], "AAC");
    assert_eq!(
        swing["streams"],
        json!([
            {"url": SWING[0], "codec": "AAC", "bitrate_kbps": 128},
            {"url": SWING[1], "codec": "MP3", "bitrate_kbps": 64},
            {"url": SWING[2], "codec": null, "bitrate_kbps": null},
        ])
    );
    // A station of one stream lists that one
    assert_eq!(
        body["stations"][1]["streams"],
        json!([{"url": "http://news.test/stream", "codec": null, "bitrate_kbps": null}])
    );
    let searched = player.searched.lock().unwrap().clone().unwrap();
    assert_eq!(searched.order, SearchOrder::Popular);
    assert_eq!(searched.category, None);
}

#[tokio::test]
async fn a_search_orders_by_plays_and_filters_by_programme_type() {
    let player = Player::with_directory();
    let token = player.pair("phone-1").await;
    let t = Some(token.as_str());
    let searched = || player.searched.lock().unwrap().take().unwrap();

    let (status, body) = player
        .request("GET", "/v1/search?q=jaz&order=most_played", t, None)
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(searched().order, SearchOrder::MostPlayed);
    // Old orders still mean what they meant
    for (order, wanted) in [
        ("name", SearchOrder::Name),
        ("votes", SearchOrder::Popular),
        ("trending", SearchOrder::Popular),
        ("bitrate", SearchOrder::Popular),
    ] {
        let (status, _) = player
            .request("GET", &format!("/v1/search?order={order}"), t, None)
            .await;
        assert_eq!(status, 200);
        assert_eq!(searched().order, wanted, "{order}");
    }
    let (status, body) = player
        .request("GET", "/v1/search?order=loud", t, None)
        .await;
    assert_eq!(status, 400);
    assert_eq!(
        body["message"],
        "order must be popular, votes, trending, bitrate, name or most_played"
    );

    // By code or by name
    let (status, _) = player
        .request("GET", "/v1/search?category=24", t, None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(searched().category.as_deref(), Some("24"));
    let (status, _) = player
        .request("GET", "/v1/search?category=Jazz+music&q=fm", t, None)
        .await;
    assert_eq!(status, 200);
    let filter = searched();
    assert_eq!(filter.category.as_deref(), Some("Jazz music"));
    assert_eq!(filter.name.as_deref(), Some("fm"));
    // Empty is no filter
    let (status, _) = player.request("GET", "/v1/search?category=", t, None).await;
    assert_eq!(status, 200);
    assert_eq!(searched().category, None);
    for bad in ["0", "32", "999999999999"] {
        let (status, body) = player
            .request("GET", &format!("/v1/search?category={bad}"), t, None)
            .await;
        assert_eq!(status, 400, "{bad}");
        assert_eq!(
            body["message"],
            "category must be a programme type code from 1 to 31, or its name"
        );
    }
    let long = "x".repeat(600);
    let (status, body) = player
        .request("GET", &format!("/v1/search?category={long}"), t, None)
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body["message"].as_str().unwrap().starts_with("category"),
        "{body}"
    );
}

#[tokio::test]
async fn programme_types_are_listed_with_their_codes() {
    let player = Player::with_directory();
    let token = player.pair("phone-1").await;
    let t = Some(token.as_str());

    let (status, body) = player
        .request("GET", "/v1/categories/programme", t, None)
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["categories"],
        json!([
            {"name": "News", "code": "1", "stations": 40},
            {"name": "Jazz music", "code": "24", "stations": 18},
        ])
    );
    // Genres are as before: no code
    let (_, body) = player.request("GET", "/v1/categories/genre", t, None).await;
    assert_eq!(
        body["categories"],
        json!([{"name": "jazz", "code": null, "stations": 900}])
    );
    let (status, body) = player.request("GET", "/v1/categories/mood", t, None).await;
    assert_eq!(status, 404);
    assert_eq!(
        body["message"],
        "Categories are genre, country, language or programme"
    );
}

#[tokio::test]
async fn a_station_or_favorite_played_from_a_phone_keeps_its_other_streams() {
    let player = Player::with_directory();
    let token = player.pair("phone-1").await;
    let t = Some(token.as_str());

    let (status, body) = player
        .request(
            "POST",
            "/v1/play",
            t,
            Some(json!({"station_id": "swing-id"})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let (status, added) = player
        .request(
            "POST",
            "/v1/favorites",
            t,
            Some(json!({"station_id": "swing-id"})),
        )
        .await;
    assert_eq!(status, 201, "{added}");
    let (status, body) = player
        .request(
            "POST",
            "/v1/play",
            t,
            Some(json!({"favorite_id": added["id"]})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        player.backups.lock().unwrap().clone(),
        [vec![SWING[1], SWING[2]], vec![SWING[1], SWING[2]]]
    );
}

#[tokio::test]
async fn a_phone_picks_a_favorite_s_default_stream_and_orders_its_streams() {
    let player = Player::with_directory();
    let token = player.pair("phone-1").await;
    let t = Some(token.as_str());
    let (status, added) = player
        .request(
            "POST",
            "/v1/favorites",
            t,
            Some(json!({"station_id": "swing-id"})),
        )
        .await;
    assert_eq!(status, 201, "{added}");
    let swing = url_to_id(SWING[0]);
    let urls = |item: &Value| -> Vec<String> {
        item["streams"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["url"].as_str().unwrap().to_string())
            .collect()
    };

    // The list as old phones see it, plus streams
    let (_, list) = player.request("GET", "/v1/favorites", t, None).await;
    let item = list["favorites"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == swing.as_str())
        .unwrap()
        .clone();
    let mut old_fields = vec![
        "id",
        "name",
        "url",
        "logo",
        "logo_url",
        "country",
        "language",
        "genres",
        "codec",
        "bitrate_kbps",
        "homepage",
        "provider",
        "provider_id",
        "play_count",
        "listen_seconds",
        "added_at",
        "last_played",
    ];
    old_fields.push("streams");
    assert_eq!(fields(&item), sorted(&old_fields));
    assert_eq!(urls(&item), SWING);
    assert_eq!(item["streams"][0]["codec"], "AAC");

    // Bad edits change nothing
    let path = format!("/v1/favorites/{swing}");
    for (body, message) in [
        (
            json!({"default_url": "http://elsewhere.test/a"}),
            "default_url must be one of the favorite's streams: http://elsewhere.test/a is not one",
        ),
        (
            json!({"streams": []}),
            "streams must keep at least one stream",
        ),
        (
            json!({"streams": [SWING[0], "http://elsewhere.test/a"]}),
            "streams can only reorder or leave out the favorite's own streams: http://elsewhere.test/a is not one",
        ),
        (
            json!({"streams": [SWING[0], SWING[0]]}),
            "streams has http://swing.test/hq twice",
        ),
        (
            json!({"streams": [SWING[1]], "default_url": SWING[0]}),
            "default_url must be one of the favorite's streams: http://swing.test/hq is not one",
        ),
        (
            json!({"url": "http://swing.test/new", "default_url": SWING[1]}),
            "Give a new url, or streams and default_url, not both",
        ),
    ] {
        let (status, answer) = player.request("PATCH", &path, t, Some(body.clone())).await;
        assert_eq!(status, 400, "{body}: {answer}");
        assert_eq!(answer["message"], message, "{body}");
    }
    let (_, list) = player.request("GET", "/v1/favorites", t, None).await;
    assert!(list["favorites"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["id"] == swing.as_str() && urls(f) == SWING));

    // Reordered, the default kept: the id stays; streams can be sent as
    // GET gives them, or as URLs
    let (status, edited) = player
        .request(
            "PATCH",
            &path,
            t,
            Some(json!({"streams": [
                SWING[2],
                {"url": SWING[0], "codec": "AAC", "bitrate_kbps": 128},
            ]})),
        )
        .await;
    assert_eq!(status, 200, "{edited}");
    assert_eq!(edited["id"], swing.as_str());
    assert_eq!(edited["url"], SWING[0]);
    assert_eq!(urls(&edited), [SWING[2], SWING[0]]);
    // What was known of a stream stays with it
    assert_eq!(edited["streams"][1]["bitrate_kbps"], 128);

    // A new default: a new id, as with a new url
    let (status, edited) = player
        .request("PATCH", &path, t, Some(json!({"default_url": SWING[2]})))
        .await;
    assert_eq!(status, 200, "{edited}");
    let hls = url_to_id(SWING[2]);
    assert_eq!(edited["id"], hls.as_str());
    assert_eq!(edited["url"], SWING[2]);
    assert_eq!(urls(&edited), [SWING[2], SWING[0]]);
    // The window heard of both edits
    assert_eq!(player.edits.lock().unwrap().len(), 2);

    // Leaving out the default: the first left becomes it
    let (status, edited) = player
        .request(
            "PATCH",
            &format!("/v1/favorites/{hls}"),
            t,
            Some(json!({"streams": [SWING[0]]})),
        )
        .await;
    assert_eq!(status, 200, "{edited}");
    assert_eq!(edited["id"], swing.as_str());
    assert_eq!(urls(&edited), [SWING[0]]);
}

#[tokio::test]
async fn a_search_gives_no_total_it_can_t_stand_by() {
    let player = Player::with_directory();
    let token = player.pair("phone-1").await;
    let t = Some(token.as_str());

    // Codec and bitrate are checked page by page: the directory's count
    // would be of stations they leave out too
    for query in [
        "codec=AAC",
        "min_bitrate=96",
        "q=swing&codec=aac&min_bitrate=1",
    ] {
        let (status, body) = player
            .request("GET", &format!("/v1/search?{query}"), t, None)
            .await;
        assert_eq!(status, 200, "{query}: {body}");
        assert_eq!(fields(&body), sorted(&["stations", "has_more", "total"]));
        assert_eq!(body["total"], Value::Null, "{query}");
    }
    // Given empty they filter nothing, and the count holds
    let (_, body) = player
        .request("GET", "/v1/search?codec=&min_bitrate=", t, None)
        .await;
    assert_eq!(body["total"], 1234);

    // A directory that didn't answer isn't counted
    let player = Player::with_a_directory_down();
    let token = player.pair("phone-1").await;
    let (status, body) = player
        .request("GET", "/v1/search?q=swing", Some(token.as_str()), None)
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["stations"].as_array().unwrap().len(), 2);
    assert_eq!(body["total"], Value::Null);
}

#[tokio::test]
async fn an_old_phone_s_edits_of_a_favorite_with_several_streams_work_as_before() {
    let player = Player::with_directory();
    let token = player.pair("phone-1").await;
    let t = Some(token.as_str());
    let (status, added) = player
        .request(
            "POST",
            "/v1/favorites",
            t,
            Some(json!({"station_id": "swing-id"})),
        )
        .await;
    assert_eq!(status, 201, "{added}");
    let swing = url_to_id(SWING[0]);
    let urls = |item: &Value| -> Vec<String> {
        item["streams"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["url"].as_str().unwrap().to_string())
            .collect()
    };

    // A new name, the fields it knows sent back as they are: the same id,
    // the streams untouched
    let (status, edited) = player
        .request(
            "PATCH",
            &format!("/v1/favorites/{swing}"),
            t,
            Some(json!({"name": "Swing", "url": SWING[0], "logo_url": "", "country": ""})),
        )
        .await;
    assert_eq!(status, 200, "{edited}");
    assert_eq!(edited["id"], swing.as_str());
    assert_eq!(edited["name"], "Swing");
    assert_eq!(urls(&edited), SWING);
    assert_eq!(edited["streams"][0]["bitrate_kbps"], 128);

    // A new url: the default stream moves to it where it is, the others
    // stay, and the id is the new url's, as it always was
    let (status, edited) = player
        .request(
            "PATCH",
            &format!("/v1/favorites/{swing}"),
            t,
            Some(json!({"url": "http://swing.test/new"})),
        )
        .await;
    assert_eq!(status, 200, "{edited}");
    let new = url_to_id("http://swing.test/new");
    assert_eq!(edited["id"], new.as_str());
    assert_eq!(edited["url"], "http://swing.test/new");
    assert_eq!(urls(&edited), ["http://swing.test/new", SWING[1], SWING[2]]);

    // A form that sends the url as it is with a pick from the list
    let (status, edited) = player
        .request(
            "PATCH",
            &format!("/v1/favorites/{new}"),
            t,
            Some(json!({"name": "Swing", "url": "http://swing.test/new", "default_url": SWING[1]})),
        )
        .await;
    assert_eq!(status, 200, "{edited}");
    assert_eq!(edited["id"], url_to_id(SWING[1]).as_str());
    assert_eq!(edited["url"], SWING[1]);
    assert_eq!(edited["codec"], "MP3");
    assert_eq!(urls(&edited), ["http://swing.test/new", SWING[1], SWING[2]]);

    // An address too long to name in the answer
    let long = format!("http://swing.test/{}", "x".repeat(3000));
    let (status, answer) = player
        .request(
            "PATCH",
            &format!("/v1/favorites/{}", url_to_id(SWING[1])),
            t,
            Some(json!({"default_url": long})),
        )
        .await;
    assert_eq!(status, 400, "{answer}");
    assert_eq!(
        answer["message"],
        "a stream's url is too long (at most 2048 characters)"
    );
}
