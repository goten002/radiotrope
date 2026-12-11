//! Stream resolver
//!
//! Orchestrates URL resolution: follows playlists, detects HLS,
//! and returns a `ResolvedStream` ready for the audio engine.

use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::Receiver;

use crate::config::network::{CONNECT_RETRY_MS, MAX_PLAYLIST_DEPTH};
use crate::error::{RadioError, Result};
use crate::stream::cancel::StreamCancel;
use crate::stream::hls::{resolve_hls, HlsFound, HlsReader, HlsSegmentFormat, MediaFound};
use crate::stream::icy::{IcyReader, Opened};
use crate::stream::metadata::StreamMetadata;
use crate::stream::playlist::{first_that_works, read_playlist, PlaylistCheck, Step};
use crate::stream::types::{ResolvedStream, StreamInfo, StreamType};
use crate::stream::Deadline;

/// Resolves a station URL into a playable stream
pub struct StreamResolver;

impl StreamResolver {
    /// Resolve a URL to a `ResolvedStream`.
    ///
    /// 1. Follow PLS/M3U playlist chains, trying a playlist's entries in
    ///    turn until one plays
    /// 2. If HLS → resolve HLS → HlsReader
    /// 3. Otherwise → IcyReader (works for ICY and non-ICY servers), unless
    ///    the address turns out to serve a playlist: then back to 1
    pub fn resolve(url: &str) -> Result<ResolvedStream> {
        Self::resolve_cancellable(url, &StreamCancel::new())
    }

    /// [`StreamResolver::resolve`], stopped by `cancel`: cancelling it while
    /// resolving ends the resolve with [`RadioError::Cancelled`] (at once
    /// while waiting for the first audio, otherwise after the request in
    /// flight), and once resolved it stops the stream
    /// ([`ResolvedStream::cancel`] is `cancel`).
    ///
    /// The whole resolve, up to the first audio, takes at most
    /// [`RESOLVE_TIMEOUT_SECS`](crate::config::timeouts::RESOLVE_TIMEOUT_SECS)
    /// (a stalled ICY server's reply to its request can take longer). A step
    /// that runs out of time fails with its own reason, such as the HTTP
    /// status of an HLS segment. When none of a playlist's entries plays,
    /// the first one's reason is given.
    pub fn resolve_cancellable(url: &str, cancel: &StreamCancel) -> Result<ResolvedStream> {
        Self::resolve_by(url, cancel, Deadline::for_resolve())
    }

    /// The first connection after the computer sat idle can fail at once:
    /// the station's name lookup fails while the system's or the router's
    /// DNS cache wakes up, and the same request works a moment later. A
    /// station that fails to connect like that is tried once more, after
    /// [`CONNECT_RETRY_MS`], if the deadline leaves time for it.
    fn resolve_by(url: &str, cancel: &StreamCancel, deadline: Deadline) -> Result<ResolvedStream> {
        let open = || Self::open_address(url, url, None, MAX_PLAYLIST_DEPTH, cancel, deadline);
        match open() {
            Err(e) if is_connect_failure(&e) => {
                log::debug!("Could not connect to {url} ({e}), trying once more");
                if !cancel.sleep(Duration::from_millis(CONNECT_RETRY_MS)) {
                    return Err(RadioError::Cancelled);
                }
                if deadline.check().is_err() {
                    return Err(e);
                }
                open()
            }
            result => result,
        }
    }

    /// Open `address`, which the station's `url` led to: an HLS stream, a
    /// stream, or the first of a playlist's entries that plays. `kind` is
    /// the kind of playlist the address is known to serve. Each address
    /// read is one level of `depth`.
    fn open_address(
        url: &str,
        address: &str,
        kind: Option<PlaylistCheck>,
        depth: usize,
        cancel: &StreamCancel,
        deadline: Deadline,
    ) -> Result<ResolvedStream> {
        if cancel.is_cancelled() {
            return Err(RadioError::Cancelled);
        }
        if depth == 0 {
            return Err(RadioError::Stream("Playlist nesting too deep".to_string()));
        }
        let next = |address: &str, kind| {
            Self::open_address(url, address, kind, depth - 1, cancel, deadline)
        };
        match read_playlist(address, kind, cancel, deadline)? {
            Step::Entries(entries) => {
                first_that_works(&entries, deadline, |entry| next(entry, None))
            }
            Step::Hls => match resolve_hls(address, cancel, deadline)? {
                HlsFound::Media(media) => Self::open_hls(url, address, &media, cancel, deadline),
                // A plain list named like HLS (`.m3u8`)
                HlsFound::Playlist(kind) => next(address, Some(kind)),
            },
            Step::Stream => {
                let playback_position = Arc::new(AtomicU64::new(0));
                let opened = IcyReader::open_detecting(
                    address,
                    Some(playback_position.clone()),
                    cancel.clone(),
                    deadline,
                )?;
                match opened {
                    Opened::Stream(reader, metadata_rx) => Ok(Self::direct(
                        url,
                        address,
                        reader,
                        metadata_rx,
                        playback_position,
                        cancel,
                    )),
                    // The address serves a playlist
                    Opened::Playlist(kind) => next(address, Some(kind)),
                }
            }
        }
    }

    /// The stream at `address`, which the station's `url` led to
    fn direct(
        url: &str,
        address: &str,
        icy_reader: IcyReader,
        metadata_rx: Receiver<StreamMetadata>,
        playback_position: Arc<AtomicU64>,
        cancel: &StreamCancel,
    ) -> ResolvedStream {
        let content_type = icy_reader.headers.content_type.clone();
        let station_name = icy_reader.headers.station_name.clone();
        let bitrate = icy_reader.headers.bitrate;
        let format_hint = Self::detect_format_hint(address, content_type.as_deref());
        let bytes_received = icy_reader.bytes_received.clone();

        ResolvedStream {
            reader: Box::new(icy_reader),
            metadata_rx: Some(metadata_rx),
            info: StreamInfo {
                original_url: url.to_string(),
                resolved_url: address.to_string(),
                stream_type: StreamType::Direct,
                format_hint,
                content_type,
                station_name,
                bitrate,
            },
            bytes_received: Some(bytes_received),
            segments_downloaded: None,
            hls_rates: None,
            playback_position: Some(playback_position),
            cancel: cancel.clone(),
        }
    }

    /// Open the HLS stream whose media playlist `playlist_url` (found from
    /// the station's `url`) led to
    fn open_hls(
        url: &str,
        playlist_url: &str,
        media: &MediaFound,
        cancel: &StreamCancel,
        deadline: Deadline,
    ) -> Result<ResolvedStream> {
        if cancel.is_cancelled() {
            return Err(RadioError::Cancelled);
        }
        let playback_position = Arc::new(AtomicU64::new(0));
        let (hls_reader, metadata_rx) = HlsReader::open_resolved(
            media,
            playlist_url,
            url,
            Some(playback_position.clone()),
            cancel.clone(),
            deadline,
        )?;

        let format_hint = match hls_reader.detected_format {
            HlsSegmentFormat::Fmp4 => Some("mp4".to_string()),
            _ => Some("aac".to_string()),
        };

        let bytes_received = hls_reader.bytes_received.clone();
        let segments_downloaded = hls_reader.segments_downloaded.clone();
        // The first segment is in: its size over its time is the bitrate
        let rates = hls_reader.rates.clone();

        Ok(ResolvedStream {
            reader: Box::new(hls_reader),
            metadata_rx: Some(metadata_rx),
            info: StreamInfo {
                original_url: url.to_string(),
                resolved_url: media.url.clone(),
                stream_type: StreamType::Hls,
                format_hint,
                content_type: None,
                station_name: None,
                bitrate: rates.bitrate_kbps(),
            },
            bytes_received: Some(bytes_received),
            segments_downloaded: Some(segments_downloaded),
            hls_rates: Some(rates),
            playback_position: Some(playback_position),
            cancel: cancel.clone(),
        })
    }

    /// Detect a format hint from content-type and/or URL extension
    pub fn detect_format_hint(url: &str, content_type: Option<&str>) -> Option<String> {
        // Content-type takes priority
        if let Some(ct) = content_type {
            let ct_lower = ct.to_lowercase();
            if ct_lower.contains("audio/mpeg") || ct_lower.contains("audio/mp3") {
                return Some("mp3".to_string());
            }
            if ct_lower.contains("audio/aac") || ct_lower.contains("audio/aacp") {
                return Some("aac".to_string());
            }
            if ct_lower.contains("audio/ogg") || ct_lower.contains("application/ogg") {
                return Some("ogg".to_string());
            }
            if ct_lower.contains("audio/flac") {
                return Some("flac".to_string());
            }
            if ct_lower.contains("audio/opus") {
                return Some("opus".to_string());
            }
            if ct_lower.contains("audio/x-mpegurl")
                || ct_lower.contains("application/vnd.apple.mpegurl")
            {
                return Some("m3u8".to_string());
            }
        }

        // Fallback to URL extension
        let lower = url.to_lowercase();
        let path = lower.split('?').next().unwrap_or(&lower);
        if let Some(ext) = path.rsplit('.').next() {
            match ext {
                "mp3" => return Some("mp3".to_string()),
                "aac" | "adts" => return Some("aac".to_string()),
                "ogg" | "oga" => return Some("ogg".to_string()),
                "opus" => return Some("opus".to_string()),
                "flac" => return Some("flac".to_string()),
                "m4a" | "mp4" => return Some("mp4".to_string()),
                _ => {}
            }
        }

        None
    }
}

/// Whether `e` is a request that never reached the station: its name
/// didn't look up, or the connection was refused. A timeout is
/// not one: it already took its time, and the deadline has little left.
fn is_connect_failure(e: &RadioError) -> bool {
    matches!(e, RadioError::Network(e) if e.is_connect() && !e.is_timeout())
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- detect_format_hint ---

    #[test]
    fn hint_from_content_type_mpeg() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream", Some("audio/mpeg")),
            Some("mp3".to_string())
        );
    }

    #[test]
    fn hint_from_content_type_mp3() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream", Some("audio/mp3")),
            Some("mp3".to_string())
        );
    }

    #[test]
    fn hint_from_content_type_aac() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream", Some("audio/aac")),
            Some("aac".to_string())
        );
    }

    #[test]
    fn hint_from_content_type_aacp() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream", Some("audio/aacp")),
            Some("aac".to_string())
        );
    }

    #[test]
    fn hint_from_content_type_ogg() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream", Some("audio/ogg")),
            Some("ogg".to_string())
        );
    }

    #[test]
    fn hint_from_content_type_application_ogg() {
        assert_eq!(
            StreamResolver::detect_format_hint(
                "http://example.com/stream",
                Some("application/ogg")
            ),
            Some("ogg".to_string())
        );
    }

    #[test]
    fn hint_from_content_type_flac() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream", Some("audio/flac")),
            Some("flac".to_string())
        );
    }

    #[test]
    fn hint_from_content_type_opus() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream", Some("audio/opus")),
            Some("opus".to_string())
        );
    }

    #[test]
    fn hint_from_url_mp3() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream.mp3", None),
            Some("mp3".to_string())
        );
    }

    #[test]
    fn hint_from_url_aac() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream.aac", None),
            Some("aac".to_string())
        );
    }

    #[test]
    fn hint_from_url_ogg() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream.ogg", None),
            Some("ogg".to_string())
        );
    }

    #[test]
    fn hint_from_url_flac() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream.flac", None),
            Some("flac".to_string())
        );
    }

    #[test]
    fn hint_from_url_m4a() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream.m4a", None),
            Some("mp4".to_string())
        );
    }

    #[test]
    fn hint_from_url_with_query() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream.mp3?sid=1", None),
            Some("mp3".to_string())
        );
    }

    #[test]
    fn hint_content_type_overrides_url() {
        // Content-type says AAC but URL says .mp3 → AAC wins
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream.mp3", Some("audio/aac")),
            Some("aac".to_string())
        );
    }

    #[test]
    fn hint_unknown_returns_none() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream", None),
            None
        );
    }

    #[test]
    fn hint_unknown_content_type_falls_to_url() {
        assert_eq!(
            StreamResolver::detect_format_hint(
                "http://example.com/stream.mp3",
                Some("application/octet-stream")
            ),
            Some("mp3".to_string())
        );
    }

    #[test]
    fn hint_case_insensitive_content_type() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream", Some("Audio/MPEG")),
            Some("mp3".to_string())
        );
    }

    // --- Content-type edge cases ---

    #[test]
    fn hint_content_type_with_charset() {
        assert_eq!(
            StreamResolver::detect_format_hint(
                "http://example.com/stream",
                Some("audio/mpeg; charset=utf-8")
            ),
            Some("mp3".to_string())
        );
    }

    #[test]
    fn hint_content_type_with_parameters() {
        assert_eq!(
            StreamResolver::detect_format_hint(
                "http://example.com/stream",
                Some("audio/aac;level=3")
            ),
            Some("aac".to_string())
        );
    }

    #[test]
    fn hint_empty_content_type() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream.mp3", Some("")),
            Some("mp3".to_string()) // falls through to URL
        );
    }

    #[test]
    fn hint_content_type_x_mpegurl() {
        assert_eq!(
            StreamResolver::detect_format_hint(
                "http://example.com/stream",
                Some("audio/x-mpegurl")
            ),
            Some("m3u8".to_string())
        );
    }

    #[test]
    fn hint_content_type_apple_mpegurl() {
        assert_eq!(
            StreamResolver::detect_format_hint(
                "http://example.com/stream",
                Some("application/vnd.apple.mpegurl")
            ),
            Some("m3u8".to_string())
        );
    }

    // --- URL extension edge cases ---

    #[test]
    fn hint_from_url_adts() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream.adts", None),
            Some("aac".to_string())
        );
    }

    #[test]
    fn hint_from_url_oga() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream.oga", None),
            Some("ogg".to_string())
        );
    }

    #[test]
    fn hint_from_url_opus() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream.opus", None),
            Some("opus".to_string())
        );
    }

    #[test]
    fn hint_from_url_mp4() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream.mp4", None),
            Some("mp4".to_string())
        );
    }

    #[test]
    fn hint_unknown_extension() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream.wav", None),
            None
        );
    }

    #[test]
    fn hint_no_extension_no_content_type() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream", None),
            None
        );
    }

    #[test]
    fn hint_double_extension_takes_last() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/file.tar.mp3", None),
            Some("mp3".to_string())
        );
    }

    #[test]
    fn hint_url_with_fragment() {
        // Fragment is NOT stripped by the '?' split, so .mp3#section → ext = "mp3#section" → no match
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream.mp3#section", None),
            None
        );
    }

    #[test]
    fn hint_url_only_extension() {
        assert_eq!(
            StreamResolver::detect_format_hint(".mp3", None),
            Some("mp3".to_string())
        );
    }

    #[test]
    fn hint_url_with_port() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com:8000/stream.mp3", None),
            Some("mp3".to_string())
        );
    }

    #[test]
    fn hint_url_case_insensitive() {
        assert_eq!(
            StreamResolver::detect_format_hint("http://example.com/stream.MP3", None),
            Some("mp3".to_string())
        );
    }

    #[test]
    fn hint_url_aac_with_complex_query() {
        assert_eq!(
            StreamResolver::detect_format_hint(
                "http://example.com/stream.aac?token=abc&quality=high",
                None
            ),
            Some("aac".to_string())
        );
    }

    // --- Cancelling ---

    mod cancel {
        use super::*;
        use crate::stream::test_server::{Route, TestServer};
        use std::thread;
        use std::time::{Duration, Instant};

        /// A live stream that sends its headers and then nothing
        fn silent_station() -> Route {
            Route::new(Vec::new())
                .header("Content-Type", "audio/mpeg")
                .without_length()
                .stall()
        }

        /// How soon a cancelled resolve must end. Uncancelled, these waits
        /// last until the 12 s first-data timeout (`RESOLVE_TIMEOUT_SECS`,
        /// `FIRST_SEGMENT_TIMEOUT_SECS`), so ending within this means the
        /// cancel woke them; it leaves room for a busy test machine.
        const CANCELLED_PROMPTLY: Duration = Duration::from_secs(2);

        /// Resolve `url` on a thread and cancel it once `waiting` holds.
        /// Returns the result and how long the resolve ran after the cancel.
        fn resolve_then_cancel(
            url: String,
            waiting: impl Fn() -> bool,
        ) -> (Result<ResolvedStream>, Duration) {
            let cancel = StreamCancel::new();
            let (tx, rx) = crossbeam_channel::bounded(1);
            let resolve_cancel = cancel.clone();
            thread::spawn(move || {
                let result = StreamResolver::resolve_cancellable(&url, &resolve_cancel);
                let _ = tx.send((result, Instant::now()));
            });
            let deadline = Instant::now() + Duration::from_secs(3);
            while !waiting() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            assert!(waiting(), "the resolve never got to the wait");
            // Let the waiting request's response arrive
            thread::sleep(Duration::from_millis(100));
            let cancelled_at = Instant::now();
            cancel.cancel();
            let (result, ended_at) = rx
                .recv_timeout(Duration::from_secs(3))
                .expect("the resolve must end once cancelled");
            (result, ended_at.saturating_duration_since(cancelled_at))
        }

        #[test]
        fn a_cancelled_resolve_makes_no_request() {
            let server = TestServer::start();
            server.route("/live.pls", Route::new("[playlist]\nFile1=/live\n"));
            let cancel = StreamCancel::new();
            cancel.cancel();
            let result = StreamResolver::resolve_cancellable(&server.url("/live.pls"), &cancel);
            assert!(matches!(result, Err(RadioError::Cancelled)));
            assert_eq!(server.hits("/live.pls"), 0);
        }

        #[test]
        fn cancelling_while_a_station_is_silent_ends_the_resolve_at_once() {
            let server = TestServer::start();
            server.route("/live", silent_station());
            let (result, took) =
                resolve_then_cancel(server.url("/live"), || server.hits("/live") > 0);
            assert!(matches!(result, Err(RadioError::Cancelled)));
            assert!(took < CANCELLED_PROMPTLY, "took {took:?}");
        }

        #[test]
        fn cancelling_while_waiting_for_the_first_hls_segment_ends_the_resolve_at_once() {
            let server = TestServer::start();
            server.route(
                "/live.m3u8",
                Route::new(
                    "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n\
                     #EXTINF:2.0,\nseg1.aac\n",
                ),
            );
            server.route("/seg1.aac", silent_station());
            let (result, took) =
                resolve_then_cancel(server.url("/live.m3u8"), || server.hits("/seg1.aac") > 0);
            assert!(matches!(result, Err(RadioError::Cancelled)));
            assert!(took < CANCELLED_PROMPTLY, "took {took:?}");
        }

        #[test]
        fn the_resolved_stream_carries_the_cancel() {
            let server = TestServer::start();
            server.route(
                "/live",
                Route::new(vec![0x55; 4096])
                    .header("Content-Type", "audio/mpeg")
                    .without_length()
                    .stall(),
            );
            let cancel = StreamCancel::new();
            let resolved =
                StreamResolver::resolve_cancellable(&server.url("/live"), &cancel).unwrap();
            assert!(!resolved.cancel.is_cancelled());
            // Dropping a stream nobody plays (a stale resolve) stops it
            drop(resolved);
            assert!(cancel.is_cancelled());
        }
    }

    // --- A station that fails to connect is tried once more ---

    mod connect_retry {
        use super::*;
        use crate::config::timeouts::RESOLVE_TIMEOUT_SECS;
        use crate::stream::id3::test_util::frame;
        use crate::stream::test_server::{Route, TestServer};
        use std::net::TcpListener;
        use std::thread;
        use std::time::{Duration, Instant};

        /// A local address nothing listens on (yet)
        fn free_address() -> String {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().to_string()
        }

        #[test]
        fn a_station_that_refuses_the_first_try_plays_on_the_second() {
            let address = free_address();
            // The station comes up after the first try was refused
            let server = thread::spawn({
                let address = address.clone();
                move || {
                    thread::sleep(Duration::from_millis(300));
                    let server = TestServer::bind(&address).unwrap();
                    server.route(
                        "/live",
                        Route::new(frame(4096))
                            .header("Content-Type", "audio/mpeg")
                            .without_length()
                            .stall(),
                    );
                    server
                }
            });
            let resolved = StreamResolver::resolve(&format!("http://{address}/live")).unwrap();
            assert_eq!(server.join().unwrap().hits("/live"), 1);
            assert_eq!(resolved.info.stream_type, StreamType::Direct);
        }

        #[test]
        fn a_station_that_never_answers_fails_after_the_second_try() {
            let url = format!("http://{}/live", free_address());
            let started = Instant::now();
            let result = StreamResolver::resolve(&url);
            assert!(
                matches!(&result, Err(e) if is_connect_failure(e)),
                "{:?}",
                result.err()
            );
            let took = started.elapsed();
            assert!(
                took >= Duration::from_millis(CONNECT_RETRY_MS),
                "took {took:?}"
            );
            // Windows takes about 2 s to give up on a refused local port
            assert!(
                took < Duration::from_secs(RESOLVE_TIMEOUT_SECS),
                "took {took:?}"
            );
        }

        #[test]
        fn cancelling_before_the_second_try_ends_the_resolve_at_once() {
            let url = format!("http://{}/live", free_address());
            let cancel = StreamCancel::new();
            let resolve_cancel = cancel.clone();
            let resolve =
                thread::spawn(move || StreamResolver::resolve_cancellable(&url, &resolve_cancel));
            thread::sleep(Duration::from_millis(300));
            let cancelled_at = Instant::now();
            cancel.cancel();
            let result = resolve.join().unwrap();
            assert!(matches!(result, Err(RadioError::Cancelled)));
            // At once, or (Windows) once the refused first try returns
            let took = cancelled_at.elapsed();
            assert!(took < Duration::from_secs(3), "took {took:?}");
        }

        #[test]
        fn a_station_that_answers_with_an_error_is_not_tried_again() {
            let server = TestServer::start();
            server.route("/live", Route::status(503));
            let result = StreamResolver::resolve(&server.url("/live"));
            assert!(result.is_err());
            assert_eq!(server.hits("/live"), 1);
        }
    }

    mod mirrors {
        use super::*;
        use crate::stream::id3::test_util::frame;
        use crate::stream::test_server::{Route, TestServer};
        use std::time::{Duration, Instant};

        fn station(audio: Vec<u8>) -> Route {
            Route::new(audio)
                .header("Content-Type", "audio/mpeg")
                .without_length()
                .stall()
        }

        /// A PLS listing `paths` of `server`
        fn pls(server: &TestServer, paths: &[&str]) -> Route {
            let mut list = String::from("[playlist]\n");
            for (i, path) in paths.iter().enumerate() {
                list.push_str(&format!("File{}={}\n", i + 1, server.url(path)));
            }
            Route::new(list)
        }

        #[test]
        fn a_dead_entry_falls_back_to_the_next() {
            let server = TestServer::start();
            server.route("/station.pls", pls(&server, &["/gone", "/down", "/live"]));
            server.route("/down", Route::status(503));
            server.route("/live", station(frame(4096)));
            let resolved = StreamResolver::resolve(&server.url("/station.pls")).unwrap();
            assert_eq!(resolved.info.resolved_url, server.url("/live"));
            assert_eq!(resolved.info.original_url, server.url("/station.pls"));
            assert_eq!(server.hits("/gone"), 1);
            assert_eq!(server.hits("/down"), 1);
        }

        #[test]
        fn an_entry_that_is_a_playlist_falls_back_too() {
            let server = TestServer::start();
            server.route("/station.m3u", pls(&server, &["/gone.m3u", "/live"]));
            server.route("/live", station(frame(4096)));
            let resolved = StreamResolver::resolve(&server.url("/station.m3u")).unwrap();
            assert_eq!(resolved.info.resolved_url, server.url("/live"));
        }

        #[test]
        fn when_none_plays_the_first_reason_is_given() {
            let server = TestServer::start();
            server.route("/station.pls", pls(&server, &["/gone", "/down"]));
            server.route("/down", Route::status(503));
            let err = StreamResolver::resolve(&server.url("/station.pls"))
                .err()
                .unwrap();
            assert!(err.to_string().contains("404"), "{err}");
            assert_eq!(server.hits("/down"), 1);
        }

        #[test]
        fn no_more_entries_are_tried_once_the_time_is_up() {
            let server = TestServer::start();
            server.route("/station.pls", pls(&server, &["/silent", "/live"]));
            server.route("/silent", station(Vec::new()));
            server.route("/live", station(frame(4096)));
            let start = Instant::now();
            let deadline = Deadline::after(Duration::from_millis(500));
            let err = StreamResolver::resolve_by(
                &server.url("/station.pls"),
                &StreamCancel::new(),
                deadline,
            )
            .err()
            .unwrap();
            assert!(matches!(err, RadioError::Timeout(_)), "{err}");
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "{:?}",
                start.elapsed()
            );
            assert_eq!(server.hits("/live"), 0);
        }

        #[test]
        fn no_more_entries_are_tried_once_cancelled() {
            let server = TestServer::start();
            server.route("/station.pls", pls(&server, &["/silent", "/live"]));
            server.route("/silent", station(Vec::new()));
            server.route("/live", station(frame(4096)));
            let cancel = StreamCancel::new();
            let resolve_cancel = cancel.clone();
            let url = server.url("/station.pls");
            let resolve = std::thread::spawn(move || {
                StreamResolver::resolve_cancellable(&url, &resolve_cancel)
            });
            let start = Instant::now();
            while server.hits("/silent") == 0 && start.elapsed() < Duration::from_secs(3) {
                std::thread::sleep(Duration::from_millis(10));
            }
            std::thread::sleep(Duration::from_millis(100));
            cancel.cancel();
            let result = resolve.join().unwrap();
            assert!(matches!(result, Err(RadioError::Cancelled)));
            assert_eq!(server.hits("/live"), 0);
        }
    }

    mod playlists_without_an_extension {
        use super::*;
        use crate::stream::id3::test_util::frame;
        use crate::stream::test_server::{Route, TestServer};
        use std::io::Read;

        /// A live MP3 station
        fn station(audio: Vec<u8>) -> Route {
            Route::new(audio)
                .header("Content-Type", "audio/mpeg")
                .header("icy-name", "Test FM")
                .without_length()
                .stall()
        }

        #[test]
        fn a_playlist_behind_a_script_leads_to_its_station() {
            let server = TestServer::start();
            server.route(
                "/listen.php?id=7",
                Route::new(format!("[playlist]\nFile1={}\n", server.url("/live")))
                    .header("Content-Type", "audio/x-scpls"),
            );
            let audio = frame(4096);
            server.route("/live", station(audio.clone()));

            let resolved = StreamResolver::resolve(&server.url("/listen.php?id=7")).unwrap();
            assert_eq!(resolved.info.stream_type, StreamType::Direct);
            assert_eq!(resolved.info.resolved_url, server.url("/live"));
            assert_eq!(resolved.info.station_name.as_deref(), Some("Test FM"));
            // The decoder gets the station's audio, not the playlist's text
            let mut start = vec![0u8; 64];
            let mut reader = resolved.reader;
            reader.read_exact(&mut start).unwrap();
            assert_eq!(start, audio[..64]);
        }

        #[test]
        fn a_bare_address_list_leads_to_its_station() {
            let server = TestServer::start();
            server.route(
                "/radio",
                Route::new(format!("{}\n", server.url("/live")))
                    .header("Content-Type", "text/plain"),
            );
            server.route("/live", station(frame(4096)));
            let resolved = StreamResolver::resolve(&server.url("/radio")).unwrap();
            assert_eq!(resolved.info.resolved_url, server.url("/live"));
        }

        #[test]
        fn a_plain_m3u_named_m3u8_leads_to_its_station() {
            // `.m3u8` is also the name of M3U lists in UTF-8. Taken for HLS,
            // the station was downloaded as a segment, until "Timeout
            // waiting for first HLS segment".
            let server = TestServer::start();
            server.route(
                "/station.m3u8",
                Route::new(format!(
                    "#EXTM3U\n#EXTINF:-1,Test FM\n{}\n",
                    server.url("/live")
                ))
                .header("Content-Type", "application/vnd.apple.mpegurl"),
            );
            let audio = frame(4096);
            server.route("/live", station(audio.clone()));

            let resolved = StreamResolver::resolve(&server.url("/station.m3u8")).unwrap();
            assert_eq!(resolved.info.stream_type, StreamType::Direct);
            assert_eq!(resolved.info.resolved_url, server.url("/live"));
            let mut start = vec![0u8; 64];
            let mut reader = resolved.reader;
            reader.read_exact(&mut start).unwrap();
            assert_eq!(start, audio[..64]);
        }

        #[test]
        fn an_address_that_redirects_to_hls_plays_hls() {
            let server = TestServer::start();
            server.route("/radio", Route::redirect(&server.url("/hls/index.m3u8")));
            server.route(
                "/hls/index.m3u8",
                Route::new(
                    "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n\
                     #EXTINF:2.0,\nseg1.aac\n",
                )
                .header("Content-Type", "application/vnd.apple.mpegurl"),
            );
            server.route("/hls/seg1.aac", Route::new(frame(2048)));

            let resolved = StreamResolver::resolve(&server.url("/radio")).unwrap();
            assert_eq!(resolved.info.stream_type, StreamType::Hls);
            assert_eq!(resolved.info.original_url, server.url("/radio"));
        }

        fn gzip(text: &str) -> Vec<u8> {
            use std::io::Write;
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(text.as_bytes()).unwrap();
            encoder.finish().unwrap()
        }

        #[test]
        fn a_gzipped_hls_playlist_behind_a_plain_address_plays_hls() {
            // Nothing in the address says playlist, so it is opened as a
            // stream: the gzipped playlist must not reach the decoder
            let server = TestServer::start();
            server.route("/radio", Route::redirect(&server.url("/hls/live")));
            server.route(
                "/hls/live",
                Route::new(gzip(
                    "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n\
                     #EXTINF:2.0,\nseg1.aac\n",
                ))
                .header("Content-Type", "application/vnd.apple.mpegurl")
                .header("Content-Encoding", "gzip"),
            );
            server.route("/hls/seg1.aac", Route::new(frame(2048)));

            let resolved = StreamResolver::resolve(&server.url("/radio")).unwrap();
            assert_eq!(resolved.info.stream_type, StreamType::Hls);
            assert_eq!(resolved.info.resolved_url, server.url("/hls/live"));
            for path in ["/radio", "/hls/live", "/hls/seg1.aac"] {
                assert_eq!(
                    server.request_header(path, "Accept-Encoding"),
                    None,
                    "{path}"
                );
            }
        }

        #[test]
        fn a_gzipped_playlist_behind_a_script_leads_to_its_station() {
            let server = TestServer::start();
            server.route(
                "/listen.php?id=7",
                Route::new(gzip(&format!(
                    "[playlist]\nFile1={}\n",
                    server.url("/live")
                )))
                .header("Content-Type", "audio/x-scpls")
                .header("Content-Encoding", "gzip"),
            );
            let audio = frame(4096);
            server.route("/live", station(audio.clone()));

            let resolved = StreamResolver::resolve(&server.url("/listen.php?id=7")).unwrap();
            assert_eq!(resolved.info.stream_type, StreamType::Direct);
            assert_eq!(resolved.info.resolved_url, server.url("/live"));
            let mut start = vec![0u8; 64];
            let mut reader = resolved.reader;
            reader.read_exact(&mut start).unwrap();
            assert_eq!(start, audio[..64]);
        }
    }
}
