//! What the radiotrope-api probe (`crates/radiotrope-probe` there) needs
//! from the engine: it resolves a station, decodes it without a sound card
//! and reads the text of what went wrong.
//!
//! This is another crate to the compiler, so it sees only what is public,
//! as the probe does. If it stops compiling or a text here changes, the
//! probe breaks at its next engine update: tell the radiotrope-api side.
//!
//! No test measures how fast anything is, and none sets the User-Agent
//! (once per process: see `user_agent.rs`).

mod support;

use std::io::{self, Read, Seek, SeekFrom};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use radiotrope::audio::decoder::start_open;
use radiotrope::audio::{CodecInfo, DecoderStats, SymphoniaSource};
use radiotrope::error::RadioError;
use radiotrope::stream::buffer::PlaybackPositionReader;
use radiotrope::stream::{
    HlsRates, MetadataSource, ResolvedStream, StreamCancel, StreamInfo, StreamMetadata,
    StreamResolver, StreamType,
};
use support::{gzipped_hls, mute, no_answer, page, status, tone_mp3, Live, Server};

/// Far longer than any wait here takes: only a hang gets this far
const HANG: Duration = Duration::from_secs(60);

/// The stream's readers return `Interrupted` while they wait for data; the
/// probe waits on
struct Patient<R>(R);

impl<R: Read> Read for Patient<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.0.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }
}

impl<R: Seek> Seek for Patient<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.seek(pos)
    }
}

/// A station opened the way the probe opens it
struct Station {
    info: StreamInfo,
    metadata: Option<Receiver<StreamMetadata>>,
    bytes: Option<Arc<AtomicU64>>,
    hls_rates: Option<Arc<HlsRates>>,
    source: SymphoniaSource,
    /// Microseconds of audio decoded
    decoded: Arc<AtomicU64>,
    codec: CodecInfo,
    label: Arc<Mutex<String>>,
    stats: Arc<DecoderStats>,
    error: Arc<Mutex<Option<String>>>,
    cancel: StreamCancel,
}

fn open(url: &str) -> Result<Station, RadioError> {
    let cancel = StreamCancel::new();
    let stream: ResolvedStream = StreamResolver::resolve_cancellable(url, &cancel)?;
    let format_hint = stream.info.format_hint.clone();
    let reader = PlaybackPositionReader::new(
        Patient(stream.reader),
        stream.playback_position.unwrap_or_default(),
    );
    let mut source = start_open(reader, format_hint)?
        .recv_timeout(HANG)
        .expect("the decoder opens or fails")?;
    let decoded = Arc::new(AtomicU64::new(0));
    source.count_decoded_time(decoded.clone());
    Ok(Station {
        info: stream.info,
        metadata: stream.metadata_rx,
        bytes: stream.bytes_received,
        hls_rates: stream.hls_rates,
        decoded,
        codec: source.codec_info(),
        label: source.codec_label(),
        stats: source.decoder_stats(),
        error: source.error_slot(),
        source,
        cancel,
    })
}

impl Station {
    /// Decode until `done`, or the end of the stream
    fn decode_until(&mut self, mut done: impl FnMut(&Self) -> bool) {
        let started = Instant::now();
        while !done(self) {
            assert!(started.elapsed() < HANG, "still not done");
            // The probe measures the level of the samples
            let samples: Vec<f32> = self.source.by_ref().take(4096).collect();
            if samples.len() < 4096 {
                return;
            }
        }
    }

    fn decoded_secs(&self) -> f64 {
        self.decoded.load(Ordering::Relaxed) as f64 / 1e6
    }

    /// The bitrate of the packets decoded
    fn audio_kbps(&self) -> f64 {
        let (bytes, micros) = self.stats.audio_totals();
        bytes as f64 * 8000.0 / micros as f64
    }
}

/// The error of a station that can't be opened
fn failure(url: &str) -> RadioError {
    match open(url) {
        Err(e) => e,
        Ok(station) => panic!("{url} opened: {:?}", station.info),
    }
}

/// The text the probe reads. Every variant is named, as the probe names
/// them, so a new or changed one stops this file from compiling.
fn text_of(error: &RadioError) -> String {
    match error {
        RadioError::Network(e) => {
            let _: &reqwest::Error = e;
            error.to_string()
        }
        RadioError::Audio(m)
        | RadioError::Stream(m)
        | RadioError::Decode(m)
        | RadioError::Timeout(m) => {
            assert_eq!(&error.to_string(), m, "the text is the message alone");
            m.clone()
        }
        RadioError::Io(e) => {
            let _: &io::Error = e;
            error.to_string()
        }
        RadioError::Cancelled => error.to_string(),
    }
}

/// `url` fails as `RadioError::Stream` with exactly this text
fn assert_stream_error(url: &str, text: &str) {
    let error = failure(url);
    assert!(matches!(error, RadioError::Stream(_)), "{error:?}");
    assert_eq!(text_of(&error), text);
}

// --- Stations that play ---

#[test]
fn a_live_station_decodes_with_its_details() {
    let server = Server::start();
    let url = server.route(
        "/live",
        Live {
            metaint: Some(4000),
            title: "Daft Punk - One More Time",
            // Enough at once for the measured bitrate
            burst: 12.0,
            ..Live::tone()
        }
        .handler(),
    );
    let mut station = open(&url).unwrap();

    assert_eq!(station.info.stream_type, StreamType::Direct);
    assert_eq!(station.info.resolved_url, url);
    assert_eq!(station.info.content_type.as_deref(), Some("audio/mpeg"));
    assert_eq!(station.info.station_name.as_deref(), Some("Test FM"));
    assert_eq!(station.info.bitrate, Some(128));
    assert!(station.hls_rates.is_none());
    let codec = &station.codec;
    assert_eq!(codec.codec_name, "MP3");
    assert_eq!((codec.sample_rate, codec.channels), (44_100, 2));
    let _: Option<u32> = codec.bits_per_sample;

    let mut song = None;
    station.decode_until(|s| {
        let songs = s.metadata.as_ref().expect("song info").try_iter();
        song = song.take().or(songs.filter(|m| !m.is_empty()).last());
        song.is_some() && s.stats.bitrate_kbps().is_some()
    });

    let song = song.expect("the song");
    assert_eq!(song.artist.as_deref(), Some("Daft Punk"));
    assert_eq!(song.title.as_deref(), Some("One More Time"));
    // The probe names every source
    let source = match song.source {
        MetadataSource::Icy => "icy",
        MetadataSource::Id3v2 => "id3v2",
        MetadataSource::Id3v1 => "id3v1",
        MetadataSource::HlsPlaylist => "hls_playlist",
    };
    assert_eq!(source, "icy");

    assert_eq!(station.stats.bitrate_kbps(), Some(128));
    let kbps = station.audio_kbps();
    assert!((120.0..136.0).contains(&kbps), "{kbps}");
    assert!(station.decoded_secs() > 1.0);
    let bytes = station.bytes.as_ref().expect("a byte count");
    assert!(bytes.load(Ordering::Relaxed) > 0);
    assert_eq!(*station.label.lock().unwrap(), "MP3");
    station.cancel.cancel();
}

#[test]
fn a_whole_file_ends_without_an_error() {
    let server = Server::start();
    let url = server.route("/file.mp3", page("audio/mpeg", tone_mp3().to_vec()));
    let mut station = open(&url).unwrap();
    station.decode_until(|_| false);

    assert_eq!(*station.error.lock().unwrap(), None);
    let decoded = station.decoded_secs();
    assert!((2.5..3.5).contains(&decoded), "{decoded}");
    let (frames, errors) = station.stats.snapshot();
    assert!(frames > 100, "{frames}");
    assert_eq!(errors, 0);
}

#[test]
fn a_playlist_leads_to_its_stream() {
    let server = Server::start();
    let stream = server.route("/live", Live::tone().handler());
    let list = server.route(
        "/radio.pls",
        page(
            "audio/x-scpls",
            format!("[playlist]\nNumberOfEntries=1\nFile1={stream}\n"),
        ),
    );
    let station = open(&list).unwrap();
    assert_eq!(station.info.resolved_url, stream);
    assert_eq!(station.info.stream_type, StreamType::Direct);
    station.cancel.cancel();
}

#[test]
fn an_hls_station_gives_its_bitrates() {
    let server = Server::start();
    let url = gzipped_hls(&server);
    let mut station = open(&url).unwrap();

    assert_eq!(station.info.stream_type, StreamType::Hls);
    assert_eq!(station.info.resolved_url, server.url("/hls/chunklist.m3u8"));
    assert_eq!(station.codec.codec_name, "MP3");
    let rates = station.hls_rates.clone().expect("HLS rates");
    // The playlist says 160, the segments are 128
    assert_eq!(rates.advertised_kbps(), Some(160));
    assert_eq!(rates.measured_kbps(), Some(128));
    assert_eq!(station.info.bitrate, Some(128));

    station.decode_until(|s| s.decoded_secs() > 1.0);
    assert!(station.decoded_secs() > 1.0);
    station.cancel.cancel();
}

// --- Stations that don't, and the words that say why ---

#[test]
fn an_http_error_gives_its_status() {
    let server = Server::start();
    for path in ["/gone", "/gone.pls", "/gone.m3u8"] {
        let url = server.route(path, status(404, "Not Found"));
        assert_stream_error(&url, "HTTP 404 Not Found");
    }
}

#[test]
fn a_web_page_is_named() {
    let server = Server::start();
    let html = || page("text/html; charset=utf-8", "<html>Listen live!</html>");
    assert_stream_error(
        &server.route("/", html()),
        "the server sent a web page instead of audio",
    );
    assert_stream_error(
        &server.route("/radio.pls", html()),
        "the server sent a web page instead of a playlist",
    );
}

#[test]
fn an_empty_playlist_is_named() {
    let server = Server::start();
    let pls = page("audio/x-scpls", "[playlist]\nNumberOfEntries=0\n");
    assert_stream_error(
        &server.route("/radio.pls", pls),
        "No stream URL found in PLS playlist",
    );
}

#[test]
fn a_master_playlist_without_variants_is_named() {
    let server = Server::start();
    let master = page(
        "application/vnd.apple.mpegurl",
        "#EXTM3U\n#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=1000,URI=\"iframes.m3u8\"\n",
    );
    assert_stream_error(
        &server.route("/master.m3u8", master),
        "No variants in master playlist",
    );
}

#[test]
fn an_encrypted_hls_station_is_named() {
    let server = Server::start();
    let media = page(
        "application/vnd.apple.mpegurl",
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:3\n#EXT-X-MEDIA-SEQUENCE:0\n\
         #EXT-X-KEY:METHOD=AES-128,URI=\"key\"\n#EXTINF:3.0,\nseg0.aac\n",
    );
    assert_stream_error(
        &server.route("/live.m3u8", media),
        "Encrypted HLS streams (AES-128) are not supported",
    );
}

#[test]
fn a_stream_that_ends_before_any_audio_is_named() {
    let server = Server::start();
    // With a length: without one the engine takes it for a live station
    // that dropped, and connects again
    assert_stream_error(
        &server.route("/empty", page("audio/mpeg", "")),
        "The stream ended before any audio",
    );
    let ended = page(
        "application/vnd.apple.mpegurl",
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:3\n#EXT-X-MEDIA-SEQUENCE:0\n\
         #EXT-X-ENDLIST\n",
    );
    assert_stream_error(
        &server.route("/ended.m3u8", ended),
        "HLS stream ended before any audio",
    );
}

#[test]
fn bytes_that_are_no_audio_are_a_probe_error() {
    let server = Server::start();
    let error = failure(&server.route("/noise", page("audio/mpeg", vec![0u8; 2000])));
    assert!(matches!(error, RadioError::Decode(_)), "{error:?}");
    // The rest is symphonia's
    let text = text_of(&error);
    assert!(text.starts_with("Probe error: "), "{text}");
}

#[test]
fn a_closed_port_cannot_be_connected_to() {
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let error = failure(&format!("http://127.0.0.1:{port}/live"));
    assert_eq!(text_of(&error), "Can't connect to 127.0.0.1");
    // The probe also asks reqwest's error itself, so its reqwest must be
    // the engine's version
    let RadioError::Network(e) = &error else {
        panic!("{error:?}");
    };
    assert!(
        e.is_connect() && !e.is_timeout() && !e.is_builder(),
        "{e:?}"
    );
    assert_eq!(e.status(), None);
    assert_eq!(e.url().and_then(|url| url.port()), Some(port));
}

/// The probe's own tests wait as long as the engine does for a connection
#[test]
fn the_connect_timeout_is_public() {
    let secs: u64 = radiotrope::config::timeouts::STREAM_CONNECT_TIMEOUT_SECS;
    assert_ne!(Duration::from_secs(secs), Duration::ZERO);
}

/// These two take as long as the engine waits for a station to start
#[test]
fn a_station_that_never_sends_audio_times_out() {
    let server = Server::start();
    let error = failure(&server.route("/live", mute()));
    assert!(matches!(error, RadioError::Timeout(_)), "{error:?}");
    assert_eq!(text_of(&error), "Timeout waiting for stream data");
}

#[test]
fn a_server_that_never_answers_times_out() {
    let server = Server::start();
    let error = failure(&server.route("/radio.pls", no_answer()));
    let RadioError::Network(e) = &error else {
        panic!("{error:?}");
    };
    assert!(e.is_timeout(), "{e:?}");
    assert_eq!(text_of(&error), "Connection timed out");
}

#[test]
fn a_cancelled_check_ends() {
    let server = Server::start();
    let url = server.route("/live", mute());
    let cancel = StreamCancel::new();
    let stop = cancel.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        stop.cancel();
    });
    let result = StreamResolver::resolve_cancellable(&url, &cancel);
    let error = result.err().expect("no stream");
    assert!(matches!(error, RadioError::Cancelled), "{error:?}");
    assert_eq!(text_of(&error), "Cancelled");
}
