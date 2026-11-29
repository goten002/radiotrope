//! Stream statistics
//!
//! `StreamStats` is a shared snapshot of all stream metrics, polled by the UI.
//! `DecoderStats` provides atomic counters for the hot decode path.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::audio::health::HealthState;
use crate::audio::types::CodecInfo;
use crate::stream::bitrate::{nominal_kbps, HlsRates};
use crate::stream::types::StreamType;

/// Snapshot of all stream statistics, updated by the engine on its 500ms tick.
#[derive(Debug, Clone)]
pub struct StreamStats {
    pub codec_info: Option<CodecInfo>,
    /// Direct (ICY) or HLS, for a station played with `play_stream`
    pub stream_type: Option<StreamType>,

    pub frames_played: u64,
    pub decode_errors: u64,
    pub bytes_received: u64,
    pub segments_downloaded: u64,
    pub sample_count: u64,

    pub health_state: HealthState,

    pub buffer_level_bytes: usize,
    pub buffer_capacity_bytes: usize,
    pub is_buffering: bool,
    /// What the station costs to receive, container included, per second
    /// of audio as a steady average (see [`data_rate_kbps`]); 0 until it
    /// is known
    pub throughput_kbps: f64,
    pub underrun_count: u32,
    pub effective_watermark: usize,
    /// Times the output ran out of decoded audio and played silence (the
    /// station stalled for longer than the audio decoded ahead)
    pub output_underruns: u64,

    pub play_started_at: Option<Instant>,
}

impl Default for StreamStats {
    fn default() -> Self {
        Self {
            codec_info: None,
            stream_type: None,
            frames_played: 0,
            decode_errors: 0,
            bytes_received: 0,
            segments_downloaded: 0,
            sample_count: 0,
            health_state: HealthState::WaitingForAudio,
            buffer_level_bytes: 0,
            buffer_capacity_bytes: 0,
            is_buffering: false,
            throughput_kbps: 0.0,
            underrun_count: 0,
            effective_watermark: 0,
            output_underruns: 0,
            play_started_at: None,
        }
    }
}

/// Thread-safe handle to shared stats
pub type SharedStats = Arc<Mutex<StreamStats>>;

/// Create a new shared stats instance
pub fn new_shared_stats() -> SharedStats {
    Arc::new(Mutex::new(StreamStats::default()))
}

/// The network data rate of the playing station in kbps, for the
/// Statistics: what it costs to receive, container included, per second
/// of audio.
///
/// The bytes received in a second of the clock say little: an HLS station
/// downloads a whole segment of 6 or 10 s at once and then nothing, and
/// every station sends a burst when it connects. So the rate is counted
/// against the audio instead, as a moving average:
///
/// * HLS: the last segments' bytes over the seconds of audio in them
///   ([`HlsRates::network_kbps`]).
/// * Otherwise `stream_kbps`: the bytes the decoder reads over the audio
///   it decodes from them (`BufferStatus::stream_kbps`). For an HLS
///   station whose segments give no durations, with the segments'
///   container added.
pub fn data_rate_kbps(hls: Option<&HlsRates>, stream_kbps: Option<f64>) -> Option<f64> {
    match hls {
        Some(hls) => hls
            .network_kbps()
            .or_else(|| hls.network_kbps_for(stream_kbps?)),
        None => stream_kbps,
    }
}

/// Audio a bitrate measurement spans before it is used, in microseconds:
/// long enough for an encoder's ups and downs to even out
const BITRATE_MEASURED_MICROS: u64 = 10_000_000;

/// Atomic counters for the hot decode path (lock-free)
pub struct DecoderStats {
    pub frames_played: AtomicU64,
    pub decode_errors: AtomicU64,
    /// Bytes of the packets decoded (the audio alone, without its container)
    pub audio_bytes: AtomicU64,
    /// Microseconds of audio decoded from them
    pub audio_micros: AtomicU64,
}

impl Default for DecoderStats {
    fn default() -> Self {
        Self::new()
    }
}

impl DecoderStats {
    /// Create a new decoder stats instance with zeroed counters
    pub fn new() -> Self {
        Self {
            frames_played: AtomicU64::new(0),
            decode_errors: AtomicU64::new(0),
            audio_bytes: AtomicU64::new(0),
            audio_micros: AtomicU64::new(0),
        }
    }

    /// A packet of `bytes` decoded to `micros` of audio
    pub fn record_audio(&self, bytes: usize, micros: u64) {
        self.audio_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        self.audio_micros.fetch_add(micros, Ordering::Relaxed);
    }

    /// The audio's bitrate in kbps as decoded so far: the packets' bytes
    /// over the time they play for. `None` until enough is decoded.
    pub fn measured_kbps(&self) -> Option<f64> {
        let micros = self.audio_micros.load(Ordering::Relaxed);
        let bytes = self.audio_bytes.load(Ordering::Relaxed);
        (micros >= BITRATE_MEASURED_MICROS).then(|| bytes as f64 * 8000.0 / micros as f64)
    }

    /// The bitrate to show for a station that doesn't give one: the
    /// standard bitrate the measured one stands for (see [`nominal_kbps`])
    pub fn bitrate_kbps(&self) -> Option<u32> {
        self.measured_kbps().and_then(nominal_kbps)
    }

    /// Increment the frames-played counter (called from decode loop)
    pub fn record_frame(&self) {
        self.frames_played.fetch_add(1, Ordering::Relaxed);
    }

    /// Increment the decode-errors counter
    pub fn record_error(&self) {
        self.decode_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Read both counters (not truly atomic pair, but close enough for stats)
    pub fn snapshot(&self) -> (u64, u64) {
        (
            self.frames_played.load(Ordering::Relaxed),
            self.decode_errors.load(Ordering::Relaxed),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- StreamStats ---

    #[test]
    fn stream_stats_default() {
        let stats = StreamStats::default();
        assert!(stats.codec_info.is_none());
        assert!(stats.stream_type.is_none());
        assert_eq!(stats.frames_played, 0);
        assert_eq!(stats.decode_errors, 0);
        assert_eq!(stats.bytes_received, 0);
        assert_eq!(stats.sample_count, 0);
        assert_eq!(stats.health_state, HealthState::WaitingForAudio);
        assert!(stats.play_started_at.is_none());
    }

    #[test]
    fn stream_stats_clone() {
        let stats = StreamStats {
            frames_played: 42,
            bytes_received: 1024,
            ..StreamStats::default()
        };
        let cloned = stats.clone();
        assert_eq!(cloned.frames_played, 42);
        assert_eq!(cloned.bytes_received, 1024);
    }

    #[test]
    fn stream_stats_debug() {
        let stats = StreamStats::default();
        let debug = format!("{:?}", stats);
        assert!(debug.contains("StreamStats"));
    }

    // --- SharedStats ---

    #[test]
    fn new_shared_stats_creates_default() {
        let shared = new_shared_stats();
        let stats = shared.lock().unwrap();
        assert_eq!(stats.frames_played, 0);
        assert!(stats.codec_info.is_none());
    }

    #[test]
    fn shared_stats_multiple_arcs() {
        let shared = new_shared_stats();
        let s2 = shared.clone();
        {
            let mut stats = shared.lock().unwrap();
            stats.frames_played = 100;
        }
        let stats = s2.lock().unwrap();
        assert_eq!(stats.frames_played, 100);
    }

    // --- the data rate ---

    #[test]
    fn an_hls_stations_data_rate_is_steady_from_its_first_segment() {
        // BBC Radio 1: 6.4 s MPEG-TS segments of 268 276 bytes, three at
        // once when it starts and then one every 6.4 s. Counted against
        // the clock a second at a time, that read 0, or 2 100 kbps and more.
        let hls = HlsRates::default();
        let mut downloaded = 0u64;
        let mut seen = Vec::new();
        for tick in 0..240u64 {
            let t = tick as f64 * 0.5;
            let due = if t < 1.0 { 3 } else { 3 + (t / 6.4) as u64 };
            while downloaded < due {
                downloaded += 1;
                hls.record_segment(6.4, 268_276, 258_080);
            }
            // The decoder's own rate isn't known for the first seconds
            let stream_kbps = (t > 5.0).then_some(322.6);
            seen.push(data_rate_kbps(Some(&hls), stream_kbps).unwrap());
        }
        for kbps in seen {
            assert!((kbps - 335.3).abs() < 0.1, "{kbps}");
        }
    }

    #[test]
    fn hls_without_segment_times_adds_the_container_to_the_decoders_rate() {
        let hls = HlsRates::default();
        hls.record_segment(0.0, 188_000, 184_000);
        assert_eq!(data_rate_kbps(Some(&hls), None), None);
        let kbps = data_rate_kbps(Some(&hls), Some(128.0)).unwrap();
        assert!((kbps - 130.78).abs() < 0.01, "{kbps}");
    }

    #[test]
    fn other_stations_data_rate_is_the_decoders() {
        assert_eq!(data_rate_kbps(None, None), None);
        assert_eq!(data_rate_kbps(None, Some(128.4)), Some(128.4));
    }

    // --- DecoderStats ---

    #[test]
    fn the_bitrate_is_measured_from_the_packets_decoded() {
        let stats = DecoderStats::new();
        assert_eq!(stats.bitrate_kbps(), None);
        // 128 kbps MP3 at 44.1 kHz: 417 or 418 bytes every 26.122 ms
        for i in 0..382 {
            stats.record_audio(if i % 25 < 24 { 418 } else { 417 }, 26_122);
        }
        assert_eq!(stats.bitrate_kbps(), None, "under 10 s");
        stats.record_audio(418, 26_122);
        let measured = stats.measured_kbps().unwrap();
        assert!((measured - 128.0).abs() < 0.1, "{measured}");
        assert_eq!(stats.bitrate_kbps(), Some(128));
    }

    #[test]
    fn decoder_stats_new() {
        let stats = DecoderStats::new();
        let (packets, errors) = stats.snapshot();
        assert_eq!(packets, 0);
        assert_eq!(errors, 0);
    }

    #[test]
    fn decoder_stats_record_frame() {
        let stats = DecoderStats::new();
        stats.record_frame();
        stats.record_frame();
        stats.record_frame();
        let (packets, errors) = stats.snapshot();
        assert_eq!(packets, 3);
        assert_eq!(errors, 0);
    }

    #[test]
    fn decoder_stats_record_error() {
        let stats = DecoderStats::new();
        stats.record_error();
        stats.record_error();
        let (packets, errors) = stats.snapshot();
        assert_eq!(packets, 0);
        assert_eq!(errors, 2);
    }

    #[test]
    fn decoder_stats_mixed() {
        let stats = DecoderStats::new();
        stats.record_frame();
        stats.record_error();
        stats.record_frame();
        stats.record_frame();
        stats.record_error();
        let (packets, errors) = stats.snapshot();
        assert_eq!(packets, 3);
        assert_eq!(errors, 2);
    }

    #[test]
    fn decoder_stats_arc_shared() {
        let stats = Arc::new(DecoderStats::new());
        let s2 = stats.clone();

        stats.record_frame();
        s2.record_frame();

        let (packets, _) = stats.snapshot();
        assert_eq!(packets, 2);
    }

    #[test]
    fn decoder_stats_many_increments() {
        let stats = DecoderStats::new();
        for _ in 0..10000 {
            stats.record_frame();
        }
        let (packets, _) = stats.snapshot();
        assert_eq!(packets, 10000);
    }
}
