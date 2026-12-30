//! Stream statistics
//!
//! `StreamStats` is a shared snapshot of all stream metrics, polled by the UI.
//! `DecoderStats` provides atomic counters for the hot decode path.

use std::sync::atomic::{fence, AtomicU64, Ordering};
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
    /// The bytes of the packets decoded and the audio decoded from them,
    /// read as a pair
    audio: AudioTotals,
}

/// Bytes of the packets decoded (the audio alone, without its container),
/// and microseconds of audio decoded from them, read as a pair.
///
/// One thread writes them, the decoder's; others read them. A sequence
/// number (a seqlock) tells a reader whether a packet was added while it
/// read: odd while one is being added, and moved on once it is. A reader
/// that saw it change reads again. Read as two separate counters, the
/// bitrate could take the bytes of packets whose time it hadn't, between
/// the two reads.
///
/// The decoder never waits and needs no read-modify-write: three stores a
/// packet, where two `fetch_add`s were before. Neither total can overflow:
/// a u64 of microseconds is 580,000 years, and of bytes as many at 1 GB/s.
#[derive(Default)]
struct AudioTotals {
    seq: AtomicU64,
    bytes: AtomicU64,
    micros: AtomicU64,
}

impl AudioTotals {
    /// Add a packet. Only one thread may: the decoder's.
    #[inline(always)]
    fn add(&self, bytes: u64, micros: u64) {
        self.add_with(bytes, micros, || {});
    }

    /// [`add`](Self::add), with `between` run while the packet is half
    /// added: the tests read there. Nothing is left of it in `add`.
    #[inline(always)]
    fn add_with(&self, bytes: u64, micros: u64, between: impl FnOnce()) {
        // The one writer: its own loads see its own stores
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
        // The odd number before either total, for a reader who sees a total
        fence(Ordering::Release);
        let b = self.bytes.load(Ordering::Relaxed);
        self.bytes.store(b.wrapping_add(bytes), Ordering::Relaxed);
        between();
        let m = self.micros.load(Ordering::Relaxed);
        self.micros.store(m.wrapping_add(micros), Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
    }

    /// Bytes and microseconds, of the same packets
    fn read(&self) -> (u64, u64) {
        let mut tries = 0u32;
        loop {
            if let Some(totals) = self.try_read_with(|| {}) {
                return totals;
            }
            // The decoder is a store or two from done, unless it was
            // preempted there: then let it run
            tries += 1;
            if tries < 64 {
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        }
    }

    /// The totals, or `None` if a packet was added while they were read.
    /// `between` runs between the two reads: the tests put the decoder's
    /// steps there.
    #[inline(always)]
    fn try_read_with(&self, between: impl FnOnce()) -> Option<(u64, u64)> {
        let before = self.seq.load(Ordering::Acquire);
        if before & 1 != 0 {
            return None;
        }
        let bytes = self.bytes.load(Ordering::Relaxed);
        between();
        let micros = self.micros.load(Ordering::Relaxed);
        // The totals before the number read again
        fence(Ordering::Acquire);
        (self.seq.load(Ordering::Relaxed) == before).then_some((bytes, micros))
    }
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
            audio: AudioTotals::default(),
        }
    }

    /// A packet of `bytes` decoded to `micros` of audio. Called by the
    /// decoder's thread alone.
    pub fn record_audio(&self, bytes: usize, micros: u64) {
        self.audio.add(bytes as u64, micros);
    }

    /// The bytes of the packets decoded (the audio alone, without its
    /// container), and the microseconds of audio decoded from them: the
    /// same packets in both.
    ///
    /// Used by the radiotrope-api probe: see `tests/probe_contract.rs`.
    pub fn audio_totals(&self) -> (u64, u64) {
        self.audio.read()
    }

    /// The audio's bitrate in kbps as decoded so far: the packets' bytes
    /// over the time they play for. `None` until enough is decoded.
    pub fn measured_kbps(&self) -> Option<f64> {
        let (bytes, micros) = self.audio_totals();
        (micros >= BITRATE_MEASURED_MICROS).then_some(bytes as f64 * 8000.0 / micros as f64)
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
    fn the_bitrate_never_takes_a_packets_bytes_without_its_time() {
        // 10 s of 128 kbps, then a packet decoded between the reads of the
        // bytes and of the time. Read as two counters, that gave the
        // packet's bytes over the time without it: here 228 kbps, not 207.
        let stats = DecoderStats::new();
        for _ in 0..1_000 {
            stats.record_audio(160, 10_000);
        }
        let before = stats.audio_totals();
        assert_eq!(before, (160_000, 10_000_000));
        let torn = stats
            .audio
            .try_read_with(|| stats.record_audio(125_000, 1_000_000));
        assert_eq!(torn, None, "a packet came in between: read again");
        assert_eq!(stats.audio_totals(), (285_000, 11_000_000));
        let kbps = stats.measured_kbps().unwrap();
        assert!((kbps - 207.3).abs() < 0.1, "{kbps}");
    }

    #[test]
    fn a_read_while_a_packet_is_half_added_reads_again() {
        let stats = DecoderStats::new();
        stats.record_audio(160, 10_000);
        stats.audio.add_with(160, 10_000, || {
            // The bytes are in, the time not yet
            assert_eq!(stats.audio.try_read_with(|| {}), None);
        });
        assert_eq!(stats.audio_totals(), (320, 20_000));
    }

    #[test]
    fn the_bytes_and_the_time_read_on_another_thread_are_of_the_same_packets() {
        // The decoder adds packets of 100 bytes and 25 ms at full speed,
        // another thread reads: every read must be 250 µs a byte. Read as
        // two counters, reads came out with a packet more in one than in
        // the other.
        use std::sync::atomic::AtomicBool;
        use std::thread;
        use std::time::{Duration, Instant};

        const TIME: Duration = Duration::from_secs(1);
        let stats = DecoderStats::new();
        let decoding = AtomicBool::new(true);
        let (reads, wrong) = thread::scope(|s| {
            s.spawn(|| {
                while decoding.load(Ordering::Relaxed) {
                    stats.record_audio(100, 25_000);
                }
            });
            let started = Instant::now();
            let (mut reads, mut wrong) = (0u64, None);
            while reads < 1_000 || started.elapsed() < TIME {
                let (bytes, micros) = stats.audio_totals();
                if micros != bytes * 250 {
                    wrong.get_or_insert((bytes, micros));
                }
                reads += 1;
            }
            decoding.store(false, Ordering::Relaxed);
            (reads, wrong)
        });
        assert_eq!(wrong, None, "in {reads} reads");
        let (bytes, micros) = stats.audio_totals();
        assert!(bytes > 0 && micros == bytes * 250);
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
