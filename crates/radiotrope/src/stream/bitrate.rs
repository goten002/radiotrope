//! A stream's bitrate, when the station doesn't say it
//!
//! Icecast and SHOUTcast servers advertise a bitrate (`icy-br`). HLS has no
//! such header, and many plain streams leave it out. The bitrate is then
//! measured: the bytes of audio over the seconds of audio they hold.
//!
//! * HLS: each segment's audio bytes over its `#EXTINF` duration
//!   ([`HlsRates`]), known from the first segment on. Without usable
//!   durations, the master playlist's `AVERAGE-BANDWIDTH` or `BANDWIDTH` of
//!   the variant played, as a first guess.
//! * Any stream: the bytes of the packets decoded over the time they play
//!   for (`DecoderStats::bitrate_kbps`), known after 10 s of audio. The
//!   engine uses it for a station without a bitrate, and in place of a
//!   guess.
//!
//! A measurement is close to the encoder's setting but never equal to it:
//! framing (ADTS headers, MP4 boxes, Ogg pages) adds a few percent, and
//! encoders drift a little around their target. [`nominal_kbps`] gives the
//! standard bitrate a measurement stands for (322.6 is a 320 kbps stream),
//! and the measurement itself, rounded, when it stands for none.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// The bitrates encoders are set to, in kbps
const STANDARD_KBPS: [u32; 17] = [
    8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
];

/// How far under a standard bitrate a measurement of it may be (an
/// encoder that runs a little under its target)
const UNDER: f64 = 0.96;
/// How far over: 6% and 1.5 kbps. Framing costs a fixed number of bits per
/// frame, which is a larger share of a low bitrate (ADTS headers add 1.2 kbps
/// to AAC+ and 2.6 kbps to 48 kHz AAC).
const OVER: f64 = 1.06;
const OVER_KBPS: f64 = 1.5;

/// Bitrates outside this range are not a stream's (kbps)
const MIN_KBPS: f64 = 4.0;
const MAX_KBPS: f64 = 20_000.0;

/// The bitrate to show for a stream measured at `measured` kbps of audio:
/// the standard bitrate it is within reach of, else the measurement rounded
/// (a variable bitrate or lossless stream has no standard one).
pub fn nominal_kbps(measured: f64) -> Option<u32> {
    if !measured.is_finite() || !(MIN_KBPS..=MAX_KBPS).contains(&measured) {
        return None;
    }
    // The ranges of two standard bitrates never overlap
    let standard = STANDARD_KBPS.iter().copied().find(|&kbps| {
        let kbps = f64::from(kbps);
        (kbps * UNDER..=kbps * OVER + OVER_KBPS).contains(&measured)
    });
    Some(standard.unwrap_or(measured.round() as u32))
}

/// Most that a playlist's `BANDWIDTH` is taken to be over the audio's
/// bitrate. It counts the container too (MPEG-TS adds 5 to 20%) and is the
/// peak, not the average.
const BANDWIDTH_OVER: f64 = 1.25;

/// The audio bitrate that a variant's `BANDWIDTH` (bits per second, of the
/// whole stream) stands for: the standard bitrate it is, or is at most 25%
/// over, else the value itself in kbps.
pub fn kbps_from_bandwidth(bits_per_second: u64) -> Option<u32> {
    let kbps = bits_per_second as f64 / 1000.0;
    if !(MIN_KBPS..=MAX_KBPS).contains(&kbps) {
        return None;
    }
    let standard = STANDARD_KBPS.iter().rev().copied().find(|&standard| {
        let standard = f64::from(standard);
        (standard * UNDER..=standard * BANDWIDTH_OVER).contains(&kbps)
    });
    Some(standard.unwrap_or(kbps.round() as u32))
}

/// Segments the rates are averaged over: about a minute of 6 s segments
const SEGMENTS_AVERAGED: usize = 10;

/// `#EXTINF` durations outside this range (seconds) are not believed: 0 or
/// negative from a broken packager, or far beyond any radio segment
const MIN_SEGMENT_SECS: f64 = 0.2;
const MAX_SEGMENT_SECS: f64 = 120.0;

/// Less audio than this gives no rate (seconds)
const MIN_MEASURED_SECS: f64 = 1.0;

#[derive(Debug, Clone, Copy)]
struct Segment {
    secs: f64,
    network_bytes: u64,
    audio_bytes: u64,
}

/// What an HLS stream's playlists and segments say about its bitrate.
/// Shared between the downloader, which records each segment, and whoever
/// shows the rates.
#[derive(Debug, Default)]
pub struct HlsRates {
    /// The variant's `AVERAGE-BANDWIDTH`, else `BANDWIDTH`, in bits per
    /// second, when the station's address was a master playlist
    bandwidth: Option<u64>,
    /// The last [`SEGMENTS_AVERAGED`] segments with a usable duration
    segments: Mutex<VecDeque<Segment>>,
    /// Bytes of every segment downloaded, and of the audio in them
    network_bytes: AtomicU64,
    audio_bytes: AtomicU64,
}

impl HlsRates {
    /// For a media playlist found through a master playlist's variant with
    /// this bandwidth (bits per second)
    pub fn with_bandwidth(bandwidth: Option<u64>) -> Self {
        Self {
            bandwidth: bandwidth.filter(|&b| b > 0),
            ..Self::default()
        }
    }

    /// A segment was downloaded: `network_bytes` as it came, holding
    /// `audio_bytes` of audio (without its MPEG-TS packets or ID3 tags),
    /// and `secs` long by its `#EXTINF`. A duration that can't be right
    /// leaves the segment out.
    pub fn record_segment(&self, secs: f64, network_bytes: usize, audio_bytes: usize) {
        self.network_bytes
            .fetch_add(network_bytes as u64, Ordering::Relaxed);
        self.audio_bytes
            .fetch_add(audio_bytes as u64, Ordering::Relaxed);
        if !secs.is_finite() || !(MIN_SEGMENT_SECS..=MAX_SEGMENT_SECS).contains(&secs) {
            return;
        }
        let mut segments = self.segments.lock().unwrap_or_else(|e| e.into_inner());
        if segments.len() == SEGMENTS_AVERAGED {
            segments.pop_front();
        }
        segments.push_back(Segment {
            secs,
            network_bytes: network_bytes as u64,
            audio_bytes: audio_bytes as u64,
        });
    }

    /// kbps of `bytes` summed over the segments' time
    fn kbps(&self, bytes: impl Fn(&Segment) -> u64) -> Option<f64> {
        let segments = self.segments.lock().unwrap_or_else(|e| e.into_inner());
        let secs: f64 = segments.iter().map(|s| s.secs).sum();
        let bytes: u64 = segments.iter().map(bytes).sum();
        (secs >= MIN_MEASURED_SECS && bytes > 0).then_some(bytes as f64 * 8.0 / 1000.0 / secs)
    }

    /// What the stream costs to receive, in kbps: the segments' bytes, with
    /// their container, per second of audio. Steady however the segments
    /// arrive (HLS downloads come in bursts).
    pub fn network_kbps(&self) -> Option<f64> {
        self.kbps(|s| s.network_bytes)
    }

    /// What the stream costs to receive when its segments' durations
    /// can't be used: `audio_kbps` (the audio as the decoder reads it, per
    /// second of audio) with the container the segments came in
    pub fn network_kbps_for(&self, audio_kbps: f64) -> Option<f64> {
        let network = self.network_bytes.load(Ordering::Relaxed);
        let audio = self.audio_bytes.load(Ordering::Relaxed);
        (audio > 0 && network >= audio).then_some(audio_kbps * network as f64 / audio as f64)
    }

    /// The audio's own bitrate as measured, in kbps
    pub fn audio_kbps(&self) -> Option<f64> {
        self.kbps(|s| s.audio_bytes)
    }

    /// What the master playlist advertises for the variant played, in kbps
    /// (the whole stream, container included).
    ///
    /// Used by the radiotrope-api probe: see `tests/probe_contract.rs`.
    pub fn advertised_kbps(&self) -> Option<u32> {
        let kbps = (self.bandwidth? as f64 / 1000.0).round();
        (MIN_KBPS..=MAX_KBPS).contains(&kbps).then_some(kbps as u32)
    }

    /// The audio's bitrate in kbps as the segments measure it
    pub fn measured_kbps(&self) -> Option<u32> {
        self.audio_kbps().and_then(nominal_kbps)
    }

    /// The stream's bitrate in kbps: measured from its segments, else from
    /// the master playlist. The segments come first, since they are the
    /// audio itself. `BANDWIDTH` is a peak with the container counted in,
    /// which can be far more than the audio (Radio France advertises 105
    /// kbps for a 32 kbps stream), so a bitrate from it is a first guess:
    /// the engine replaces it with the one it measures from the audio
    /// decoded.
    pub fn bitrate_kbps(&self) -> Option<u32> {
        self.measured_kbps()
            .or_else(|| self.bandwidth.and_then(kbps_from_bandwidth))
    }
}

/// Audio the stream's rate is averaged over, in microseconds
const RATE_WINDOW_MICROS: u64 = 30_000_000;
/// The least audio that gives a rate
const RATE_MIN_MICROS: u64 = 3_000_000;

/// A stream's bytes per second of audio, as a moving average: the bytes
/// the decoder has read against the audio it has decoded from them, over
/// the last 30 s of audio.
///
/// Measured against the audio and not the clock, so it reads the same
/// however the bytes arrive: a server's burst on connect, an HLS segment
/// at a time, or a slow network that the buffer evens out.
#[derive(Debug, Default)]
pub struct AudioClockRate {
    /// (microseconds decoded, bytes read), oldest first: one sample from
    /// before the window, then those within it
    samples: VecDeque<(u64, u64)>,
}

impl AudioClockRate {
    /// The decoder has read `bytes` in all and decoded `micros` of audio.
    /// To be called as the decoder asks for more: it has then used up what
    /// it read before, so the two counts match.
    pub fn record(&mut self, micros: u64, bytes: u64) {
        match self.samples.back_mut() {
            // A seek back (while the format is probed): start over
            Some(last) if bytes < last.1 || micros < last.0 => self.samples.clear(),
            // No audio since: the same point, further read
            Some(last) if micros == last.0 => {
                last.1 = bytes;
                return;
            }
            _ => {}
        }
        self.samples.push_back((micros, bytes));
        while self.samples.len() > 2
            && micros.saturating_sub(self.samples[1].0) >= RATE_WINDOW_MICROS
        {
            self.samples.pop_front();
        }
    }

    /// kbps over the window, once it spans enough audio to tell
    pub fn kbps(&self) -> Option<f64> {
        let (&(from, first), &(to, last)) = (self.samples.front()?, self.samples.back()?);
        let micros = to.saturating_sub(from);
        (micros >= RATE_MIN_MICROS)
            .then(|| last.saturating_sub(first) as f64 * 8000.0 / micros as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- AudioClockRate ---

    /// Feed `rate` a decoder that reads `block` bytes at a time from a
    /// stream of `bytes_per_sec`, for `secs` of audio, and return every
    /// reading
    fn decoded(rate: &mut AudioClockRate, bytes_per_sec: f64, block: u64, secs: f64) -> Vec<f64> {
        let (mut micros, mut bytes) = rate.samples.back().copied().unwrap_or((0, 0));
        let end = micros + (secs * 1e6) as u64;
        let mut seen = Vec::new();
        while micros < end {
            rate.record(micros, bytes);
            seen.extend(rate.kbps());
            bytes += block;
            micros += (block as f64 / bytes_per_sec * 1e6) as u64;
        }
        seen
    }

    #[test]
    fn the_rate_needs_a_few_seconds_of_audio() {
        let mut rate = AudioClockRate::default();
        assert_eq!(rate.kbps(), None);
        rate.record(0, 0);
        assert_eq!(rate.kbps(), None);
        rate.record(2_000_000, 32_000);
        assert_eq!(rate.kbps(), None);
        rate.record(4_000_000, 64_000);
        assert_eq!(rate.kbps(), Some(128.0));
    }

    #[test]
    fn the_rate_is_steady_whatever_the_block_size() {
        // The decoder reads 32 KiB at a time: 2 s of a 128 kbps stream,
        // 8 s of a 32 kbps one
        for (bytes_per_sec, kbps) in [(40_000.0, 320.0), (16_000.0, 128.0), (4_000.0, 32.0)] {
            let mut rate = AudioClockRate::default();
            let seen = decoded(&mut rate, bytes_per_sec, 32_768, 300.0);
            assert!(seen.len() > 20, "{}", seen.len());
            for reading in seen {
                assert!(
                    (reading - kbps).abs() < kbps * 0.001,
                    "{reading} for {kbps}"
                );
            }
        }
    }

    #[test]
    fn the_rate_follows_the_stream_and_forgets_what_is_older() {
        let mut rate = AudioClockRate::default();
        decoded(&mut rate, 16_000.0, 8_192, 120.0);
        assert!((rate.kbps().unwrap() - 128.0).abs() < 0.2);
        // The station changes to 64 kbps
        let seen = decoded(&mut rate, 8_000.0, 8_192, 60.0);
        assert!(
            (rate.kbps().unwrap() - 64.0).abs() < 0.2,
            "{:?}",
            rate.kbps()
        );
        // On the way it is somewhere between the two
        assert!(seen.iter().all(|kbps| (63.9..=128.1).contains(kbps)));
        // 30 s of 1 s blocks, and the sample before
        assert!(rate.samples.len() <= 32, "{}", rate.samples.len());
    }

    #[test]
    fn reads_without_new_audio_are_the_same_point() {
        let mut rate = AudioClockRate::default();
        rate.record(0, 0);
        // The probe reads on while nothing is decoded yet
        rate.record(0, 10_000);
        rate.record(0, 20_000);
        assert_eq!(rate.samples.len(), 1);
        rate.record(5_000_000, 100_000);
        assert_eq!(rate.kbps(), Some(128.0));
    }

    #[test]
    fn a_seek_back_starts_the_rate_over() {
        let mut rate = AudioClockRate::default();
        rate.record(0, 0);
        rate.record(5_000_000, 80_000);
        assert_eq!(rate.kbps(), Some(128.0));
        rate.record(5_000_000, 1_000);
        assert_eq!(rate.kbps(), None);
        rate.record(10_000_000, 41_000);
        assert_eq!(rate.kbps(), Some(64.0));
    }

    // --- nominal bitrates ---

    #[test]
    fn a_measurement_near_a_standard_bitrate_is_that_bitrate() {
        // 320 kbps AAC at 48 kHz with its ADTS headers
        assert_eq!(nominal_kbps(322.6), Some(320));
        assert_eq!(nominal_kbps(320.0), Some(320));
        // An encoder a little under its target
        assert_eq!(nominal_kbps(125.1), Some(128));
        assert_eq!(nominal_kbps(130.4), Some(128));
        // AAC+ at 32, 48 and 64 kbps, with 1.2 kbps of ADTS headers
        assert_eq!(nominal_kbps(33.2), Some(32));
        assert_eq!(nominal_kbps(49.2), Some(48));
        assert_eq!(nominal_kbps(65.3), Some(64));
        assert_eq!(nominal_kbps(17.2), Some(16));
        assert_eq!(nominal_kbps(97.9), Some(96));
        assert_eq!(nominal_kbps(193.0), Some(192));
        assert_eq!(nominal_kbps(258.8), Some(256));
    }

    #[test]
    fn a_measurement_between_standard_bitrates_is_shown_as_measured() {
        assert_eq!(nominal_kbps(105.0), Some(105));
        assert_eq!(nominal_kbps(176.4), Some(176));
        assert_eq!(nominal_kbps(289.6), Some(290));
        // Lossless
        assert_eq!(nominal_kbps(912.3), Some(912));
        assert_eq!(nominal_kbps(1411.2), Some(1411));
    }

    #[test]
    fn no_two_standard_bitrates_claim_the_same_measurement() {
        for pair in STANDARD_KBPS.windows(2) {
            let (low, high) = (f64::from(pair[0]), f64::from(pair[1]));
            assert!(
                low * OVER + OVER_KBPS < high * UNDER,
                "{low} and {high} overlap"
            );
        }
    }

    #[test]
    fn nonsense_is_no_bitrate() {
        for measured in [0.0, -5.0, 0.3, f64::NAN, f64::INFINITY, 1e9] {
            assert_eq!(nominal_kbps(measured), None, "{measured}");
        }
    }

    #[test]
    fn a_bandwidth_stands_for_the_standard_bitrate_under_it() {
        // Written as the audio bitrate itself
        assert_eq!(kbps_from_bandwidth(128_000), Some(128));
        assert_eq!(kbps_from_bandwidth(320_000), Some(320));
        // With the MPEG-TS overhead, or 10% added as Apple's tools do
        assert_eq!(kbps_from_bandwidth(339_200), Some(320));
        assert_eq!(kbps_from_bandwidth(140_800), Some(128));
        assert_eq!(kbps_from_bandwidth(70_400), Some(64));
        assert_eq!(kbps_from_bandwidth(56_000), Some(56));
        // Far from any: the value itself
        assert_eq!(kbps_from_bandwidth(1_500_000), Some(1500));
        // Placeholders
        assert_eq!(kbps_from_bandwidth(0), None);
        assert_eq!(kbps_from_bandwidth(1), None);
        assert_eq!(kbps_from_bandwidth(u64::MAX), None);
    }

    /// A 6.4 s MPEG-TS segment of 320 kbps AAC, as BBC Radio 1 sends
    const TS_BYTES: usize = 268_276;
    const AAC_BYTES: usize = 258_080;

    #[test]
    fn segments_give_the_audio_and_the_network_rate() {
        let rates = HlsRates::default();
        assert_eq!(rates.audio_kbps(), None);
        assert_eq!(rates.network_kbps(), None);
        assert_eq!(rates.bitrate_kbps(), None);

        // Known from the first segment on
        rates.record_segment(6.4, TS_BYTES, AAC_BYTES);
        assert_eq!(rates.bitrate_kbps(), Some(320));
        let network = rates.network_kbps().unwrap();
        assert!((network - 335.3).abs() < 0.1, "{network}");
    }

    #[test]
    fn the_rates_are_averaged_over_the_last_segments() {
        let rates = HlsRates::default();
        // A variable bitrate: segments of 5.9 and 6.1 s worth of bytes
        for i in 0..40 {
            let bytes = if i % 2 == 0 { 94_400 } else { 97_600 };
            rates.record_segment(6.0, bytes + 5_000, bytes);
            if i > 0 {
                let audio = rates.audio_kbps().unwrap();
                assert!((125.0..=131.0).contains(&audio), "{audio} after {i}");
            }
        }
        assert_eq!(rates.bitrate_kbps(), Some(128));
        assert_eq!(
            rates.segments.lock().unwrap().len(),
            SEGMENTS_AVERAGED,
            "old segments are forgotten"
        );

        // The station changes to 64 kbps: the average follows
        for _ in 0..SEGMENTS_AVERAGED {
            rates.record_segment(6.0, 50_000, 48_600);
        }
        assert_eq!(rates.bitrate_kbps(), Some(64));
    }

    #[test]
    fn segments_of_different_lengths_weigh_by_their_time() {
        let rates = HlsRates::default();
        // 128 kbps: 16 000 bytes a second, in segments of 2, 10 and 3.84 s
        for secs in [2.0, 10.0, 3.84, 10.0, 2.0] {
            let bytes = (secs * 16_000.0) as usize;
            rates.record_segment(secs, bytes, bytes);
        }
        let audio = rates.audio_kbps().unwrap();
        assert!((audio - 128.0).abs() < 0.01, "{audio}");
    }

    #[test]
    fn odd_durations_are_left_out() {
        let rates = HlsRates::default();
        for secs in [0.0, -1.0, f64::NAN, f64::INFINITY, 0.01, 86_400.0] {
            rates.record_segment(secs, 100_000, 100_000);
        }
        assert_eq!(rates.audio_kbps(), None);
        assert_eq!(rates.network_kbps(), None);
        // The good ones still count
        rates.record_segment(10.0, 165_000, 160_000);
        assert_eq!(rates.bitrate_kbps(), Some(128));
        // An empty segment is no audio
        let empty = HlsRates::default();
        empty.record_segment(6.0, 0, 0);
        assert_eq!(empty.bitrate_kbps(), None);
        // Too short a time to tell
        let short = HlsRates::default();
        short.record_segment(0.5, 8_000, 8_000);
        assert_eq!(short.bitrate_kbps(), None);
    }

    #[test]
    fn the_playlist_bandwidth_is_used_until_segments_are_measured() {
        let rates = HlsRates::with_bandwidth(Some(105_600));
        assert_eq!(rates.advertised_kbps(), Some(106));
        assert_eq!(rates.bitrate_kbps(), Some(96));

        assert_eq!(rates.measured_kbps(), None);

        // Segments without usable durations change nothing
        rates.record_segment(0.0, 50_000, 48_000);
        assert_eq!(rates.bitrate_kbps(), Some(96));

        // The audio itself wins over what the playlist says
        rates.record_segment(6.0, 100_000, 96_500);
        assert_eq!(rates.bitrate_kbps(), Some(128));
        assert_eq!(rates.measured_kbps(), Some(128));
        assert_eq!(rates.advertised_kbps(), Some(106));
    }

    #[test]
    fn the_container_is_known_without_segment_times() {
        // MPEG-TS segments without usable durations: 188 bytes for 184
        let rates = HlsRates::default();
        assert_eq!(rates.network_kbps_for(128.0), None);
        for _ in 0..5 {
            rates.record_segment(0.0, 188_000, 184_000);
        }
        assert_eq!(rates.network_kbps(), None);
        let network = rates.network_kbps_for(128.0).unwrap();
        assert!((network - 130.78).abs() < 0.01, "{network}");
    }

    #[test]
    fn a_placeholder_bandwidth_is_none() {
        assert_eq!(HlsRates::with_bandwidth(Some(0)).advertised_kbps(), None);
        assert_eq!(HlsRates::with_bandwidth(Some(1)).advertised_kbps(), None);
        assert_eq!(HlsRates::with_bandwidth(Some(1)).bitrate_kbps(), None);
        assert_eq!(HlsRates::with_bandwidth(None).advertised_kbps(), None);
    }
}
