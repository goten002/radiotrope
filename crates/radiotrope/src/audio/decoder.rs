//! Audio decoder using Symphonia
//!
//! Provides `SymphoniaSource` which decodes audio streams into f32 samples,
//! supporting Opus (via libopus), MP3, AAC, FLAC, Vorbis, and more.

use std::io::{Read, Seek};
use std::num::NonZero;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError};
use rodio::Source;
use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia::core::codecs::audio::{
    AudioCodecId, AudioCodecParameters, AudioDecoder, AudioDecoderOptions,
};
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::{BitReaderLtr, MediaSourceStream, ReadBitsLtr, ReadOnlySource};
use symphonia::core::meta::MetadataOptions;
use symphonia_adapter_libopus::OpusDecoder as LibOpusDecoder;

use crate::config::timeouts::PROBE_TIMEOUT_SECS;
use crate::error::RadioError;

use super::aac::{self, AAC_SAMPLE_RATES, AOT_PS, AOT_SBR};
use super::fmp4_restart::{Fmp4Restarts, FRAGMENTS_PER_DEMUXER};
use super::stats::DecoderStats;
use super::types::CodecInfo;

// How these errors begin. The radiotrope-api probe reads the words to tell
// what is wrong with a station (see `RadioError`).
const NO_AUDIO_TRACK: &str = "No audio track found";
const UNSUPPORTED_CODEC: &str = "Unsupported codec";
const INVALID_AUDIO_FORMAT: &str = "Invalid audio format";

/// The format reader produced by a successful probe
pub type ProbedFormat = Box<dyn FormatReader>;

/// Starts a new demuxer where a fragmented MP4 stream stopped for one (see
/// [`super::fmp4_restart`]). `None` when the stream has ended.
type Restart = Box<dyn FnMut() -> Option<Result<ProbedFormat, RadioError>> + Send + Sync>;

/// Unreadable stretches the demuxer may report in a row before the stream
/// counts as broken. A live stream can carry garbage: an ICY reconnect
/// splices two streams mid-frame, and a false sync word in the join then
/// fails to parse. The demuxer resyncs on the next call.
const MAX_DEMUX_ERRORS: u32 = 100;

/// Convert a symphonia codec ID to a human-readable name
pub fn codec_type_to_name(codec: AudioCodecId) -> String {
    use symphonia::core::codecs::audio::well_known::*;
    match codec {
        CODEC_ID_AAC => "AAC".to_string(),
        CODEC_ID_FLAC => "FLAC".to_string(),
        CODEC_ID_MP3 => "MP3".to_string(),
        CODEC_ID_OPUS => "Opus".to_string(),
        CODEC_ID_VORBIS => "Vorbis".to_string(),
        CODEC_ID_PCM_U8 => "PCM 8-bit".to_string(),
        CODEC_ID_PCM_S16LE | CODEC_ID_PCM_S16BE => "PCM 16-bit".to_string(),
        CODEC_ID_PCM_S24LE | CODEC_ID_PCM_S24BE => "PCM 24-bit".to_string(),
        CODEC_ID_PCM_S32LE | CODEC_ID_PCM_S32BE => "PCM 32-bit".to_string(),
        CODEC_ID_PCM_F32LE | CODEC_ID_PCM_F32BE => "PCM 32-bit Float".to_string(),
        CODEC_ID_PCM_F64LE | CODEC_ID_PCM_F64BE => "PCM 64-bit Float".to_string(),
        CODEC_ID_PCM_ALAW => "PCM A-law".to_string(),
        CODEC_ID_PCM_MULAW => "PCM u-law".to_string(),
        CODEC_ID_ALAC => "ALAC".to_string(),
        // Not decoded: named for the message that says so
        CODEC_ID_AC3 => "AC-3".to_string(),
        CODEC_ID_EAC3 => "E-AC-3".to_string(),
        CODEC_ID_DCA => "DTS".to_string(),
        _ => "Audio".to_string(),
    }
}

/// USAC (xHE-AAC). It has an SBR of its own, but it is not HE-AAC: it
/// shows as plain AAC (only "AAC" and "AAC+" are shown)
const AOT_USAC: u32 = 42;

/// Whether an AAC stream is AAC+ (HE-AAC v1 or v2), given the rate its
/// first frame decoded at, and whether the decoder that plays it decodes
/// SBR (`decodes_sbr`).
///
/// AAC+ codes the audio at half the rate, and SBR rebuilds the top half,
/// so FDK puts out twice the rate the stream declares. ADTS (ICY, HLS TS)
/// declares that core rate in its header; MP4 gives it in the
/// AudioSpecificConfig, or names SBR there outright. The rare single-rate
/// SBR, which keeps the rate, reads as plain AAC, and so does USAC.
///
/// The name says what plays: without a decoder for AAC+ only the AAC-LC
/// core of an AAC+ stream does, at the rate it declares, and that is plain
/// AAC. That is the decoder of this stream, not the one the program
/// chose: a stream the system's decoder turns down goes to another.
pub(super) fn is_aac_plus(
    params: &AudioCodecParameters,
    decoded_rate: u32,
    decodes_sbr: bool,
) -> bool {
    let core_rate = match params.extra_data.as_deref().and_then(audio_specific_config) {
        Some((AOT_SBR | AOT_PS, core)) => return decodes_sbr || decoded_rate > core,
        Some((AOT_USAC, _)) => return false,
        Some((_, rate)) => Some(rate),
        None => params.sample_rate,
    };
    core_rate.is_some_and(|core| decoded_rate > core)
}

/// The object type and sampling rate an AudioSpecificConfig starts with
fn audio_specific_config(config: &[u8]) -> Option<(u32, u32)> {
    let mut bits = BitReaderLtr::new(config);
    let object_type = match bits.read_bits_leq32(5).ok()? {
        31 => 32 + bits.read_bits_leq32(6).ok()?,
        object_type => object_type,
    };
    let rate = match bits.read_bits_leq32(4).ok()? {
        15 => bits.read_bits_leq32(24).ok()?,
        index => *AAC_SAMPLE_RATES.get(index as usize)?,
    };
    Some((object_type, rate))
}

/// Create a codec registry with Opus support via libopus
pub fn create_codec_registry() -> CodecRegistry {
    let mut registry = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut registry);
    // AAC: the system's FDK AAC if it is installed (HE-AAC v1/v2 with
    // SBR), or the built-in AAC-LC decoder
    aac::register(&mut registry);
    registry.register_audio_decoder::<LibOpusDecoder>();
    registry
}

/// Spawn a probe thread and return the receiver immediately (non-blocking).
///
/// The probe runs on a background `"symphonia-probe"` thread. The caller can
/// poll the returned `Receiver` with `try_recv()` or block with `recv_timeout()`.
pub fn start_probe<R: Read + Seek + Send + Sync + 'static>(
    reader: R,
    format_hint: Option<String>,
) -> Result<Receiver<Result<ProbedFormat, RadioError>>, RadioError> {
    spawn_probe(reader, format_hint, Ok)
}

/// Like [`start_probe`], but also builds the [`SymphoniaSource`] on the probe
/// thread.
///
/// Building the source decodes the first packet, which reads from the
/// stream and can block for as long as the station takes to send it. Doing
/// that here keeps the caller (the engine's command loop) responsive.
///
/// An endless fragmented MP4 stream (an HLS station with fMP4 segments) is
/// read by one demuxer after another: see [`super::fmp4_restart`].
///
/// Also used by the radiotrope-api probe, as are the functions of
/// [`SymphoniaSource`] it goes on with: see `tests/probe_contract.rs`.
pub fn start_open<R: Read + Seek + Send + Sync + 'static>(
    reader: R,
    format_hint: Option<String>,
) -> Result<Receiver<Result<SymphoniaSource, RadioError>>, RadioError> {
    start_open_restarting(reader, format_hint, FRAGMENTS_PER_DEMUXER)
}

/// [`start_open`], with a new demuxer every `fragments` fragments of a
/// fragmented MP4 stream
fn start_open_restarting<R: Read + Send + Sync + 'static>(
    reader: R,
    format_hint: Option<String>,
    fragments: u32,
) -> Result<Receiver<Result<SymphoniaSource, RadioError>>, RadioError> {
    let reader = Fmp4Restarts::every(reader, fragments);
    let stream = reader.clone();
    let restart: Restart = Box::new(move || {
        stream
            .resume()
            .then(|| probe(media_source(stream.clone()), Some("mp4")))
    });
    spawn_probe(reader, format_hint, move |format| {
        let mut source = SymphoniaSource::from_probed(format)?;
        source.restart = Some(restart);
        Ok(source)
    })
}

fn media_source<R: Read + Send + Sync + 'static>(reader: R) -> MediaSourceStream<'static> {
    MediaSourceStream::new(Box::new(ReadOnlySource::new(reader)), Default::default())
}

/// Find the format of `mss` and make its demuxer
fn probe(
    mss: MediaSourceStream<'static>,
    format_hint: Option<&str>,
) -> Result<ProbedFormat, RadioError> {
    let mut hint = Hint::new();
    if let Some(ext) = format_hint {
        hint.with_extension(ext);
    }
    symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| RadioError::Decode(format!("Probe error: {}", e)))
}

fn spawn_probe<R, T, F>(
    reader: R,
    format_hint: Option<String>,
    finish: F,
) -> Result<Receiver<Result<T, RadioError>>, RadioError>
where
    R: Read + Send + Sync + 'static,
    T: Send + 'static,
    F: FnOnce(ProbedFormat) -> Result<T, RadioError> + Send + 'static,
{
    let mss = media_source(reader);

    let (tx, rx) = crossbeam_channel::bounded(1);
    std::thread::Builder::new()
        .name("symphonia-probe".to_string())
        .spawn(move || {
            let result = probe(mss, format_hint.as_deref()).and_then(finish);
            let _ = tx.send(result);
        })
        .map_err(|e| RadioError::Audio(format!("Failed to spawn probe thread: {}", e)))?;

    Ok(rx)
}

/// The first audio track of `format`
fn audio_track(format: &dyn FormatReader) -> Option<(u32, &AudioCodecParameters)> {
    format.tracks().iter().find_map(|t| match &t.codec_params {
        Some(CodecParameters::Audio(params))
            if params.codec != symphonia::core::codecs::audio::CODEC_ID_NULL_AUDIO =>
        {
            Some((t.id, params))
        }
        _ => None,
    })
}

/// Whether a decoder made for `a` goes on with `b`: the same codec with the
/// same setup
fn same_setup(a: &AudioCodecParameters, b: &AudioCodecParameters) -> bool {
    a.codec == b.codec
        && a.sample_rate == b.sample_rate
        && a.channels == b.channels
        && a.extra_data == b.extra_data
}

/// Find the first audio track of `format` and make a decoder for it
fn open_audio_track(
    format: &dyn FormatReader,
) -> Result<(u32, AudioCodecParameters, Box<dyn AudioDecoder>), RadioError> {
    let (track_id, codec_params) = audio_track(format)
        .map(|(id, params)| (id, params.clone()))
        .ok_or_else(|| RadioError::Decode(NO_AUDIO_TRACK.to_string()))?;

    let codec_name = codec_type_to_name(codec_params.codec);
    let decoder = create_codec_registry()
        .make_audio_decoder(&codec_params, &AudioDecoderOptions::default())
        .map_err(|_| RadioError::Decode(format!("{UNSUPPORTED_CODEC}: {codec_name}")))?;
    Ok((track_id, codec_params, decoder))
}

/// A symphonia-based audio source that supports Opus and other formats
pub struct SymphoniaSource {
    decoder: Box<dyn AudioDecoder>,
    format: ProbedFormat,
    track_id: u32,
    sample_buf: Option<Vec<f32>>,
    sample_idx: usize,
    channels: u16,
    sample_rate: u32,
    codec_name: String,
    /// The track being decoded, for its codec name
    codec_params: AudioCodecParameters,
    /// The output rate `codec_name` was worked out for (0: not yet). AAC
    /// and AAC+ only tell apart by the rate they decode at, which can
    /// change in mid-stream (an HLS stream moving between them).
    named_at_rate: u32,
    /// `codec_name`, shared with whoever shows it ([`Self::codec_label`])
    label: Arc<Mutex<String>>,
    bits_per_sample: Option<u32>,
    /// Stores the last non-EOF error for the engine to check after stream ends
    last_error: Arc<Mutex<Option<String>>>,
    /// Atomic decode counters (frames decoded / decode errors)
    decoder_stats: Arc<DecoderStats>,
    /// Demuxer errors since the last packet that decoded
    demux_errors: u32,
    /// Microseconds of audio decoded, for the stream buffer's byte rate
    decoded_time: Option<Arc<AtomicU64>>,
    /// For a stream that is read by one demuxer after another
    restart: Option<Restart>,
}

impl SymphoniaSource {
    /// Create a new source from a reader, auto-detecting the format
    pub fn new<R: Read + Seek + Send + Sync + 'static>(reader: R) -> Result<Self, RadioError> {
        Self::new_with_hint(reader, None)
    }

    /// Create a new source with an optional format hint (e.g., "aac", "mp4")
    ///
    /// Blocks for up to `PROBE_TIMEOUT_SECS` while probing the format and
    /// decoding the first packet, which happen on a thread of their own.
    /// After a timeout that thread is left behind, still holding `reader`:
    /// it ends once a read of `reader` returns, so a reader that can block
    /// for good (a stalled network stream) keeps it waiting for good. Give
    /// such a reader a way to end, as the engine does with a cancellable
    /// stream and [`start_open`].
    pub fn new_with_hint<R: Read + Seek + Send + Sync + 'static>(
        reader: R,
        format_hint: Option<&str>,
    ) -> Result<Self, RadioError> {
        let rx = start_open(reader, format_hint.map(|s| s.to_string()))?;

        match rx.recv_timeout(Duration::from_secs(PROBE_TIMEOUT_SECS)) {
            Ok(opened) => opened,
            Err(RecvTimeoutError::Timeout) => Err(RadioError::Timeout(format!(
                "Format probe timed out after {}s",
                PROBE_TIMEOUT_SECS
            ))),
            Err(RecvTimeoutError::Disconnected) => {
                Err(RadioError::Decode("Probe thread panicked".to_string()))
            }
        }
    }

    /// Create a `SymphoniaSource` from a completed probe.
    ///
    /// Decodes the first packet, so it reads from the stream and may block
    /// until the station sends data. [`start_open`] runs it off-thread.
    pub fn from_probed(format: ProbedFormat) -> Result<Self, RadioError> {
        let (track_id, codec_params, decoder) = open_audio_track(format.as_ref())?;

        let codec_name = codec_type_to_name(codec_params.codec);
        let channels = codec_params
            .channels
            .as_ref()
            .map(|c| c.count() as u16)
            .unwrap_or(2);
        let sample_rate = codec_params.sample_rate.unwrap_or(44100);
        let bits_per_sample = codec_params.bits_per_sample;
        if channels == 0 || sample_rate == 0 {
            return Err(RadioError::Decode(format!(
                "{INVALID_AUDIO_FORMAT}: {sample_rate} Hz, {channels} channels"
            )));
        }

        let mut source = Self {
            decoder,
            format,
            track_id,
            sample_buf: None,
            sample_idx: 0,
            channels,
            sample_rate,
            label: Arc::new(Mutex::new(codec_name.clone())),
            codec_name,
            codec_params,
            named_at_rate: 0,
            bits_per_sample,
            last_error: Arc::new(Mutex::new(None)),
            decoder_stats: Arc::new(DecoderStats::new()),
            demux_errors: 0,
            decoded_time: None,
            restart: None,
        };

        // Pre-decode the first frame to discover the actual output sample rate.
        // This is critical for HE-AAC where FDK AAC applies SBR, doubling the
        // sample rate (e.g., 24kHz→48kHz). Without this, rodio would configure
        // its resampler using the core rate from the ADTS header before any
        // frames are decoded, causing low-pitch playback. The same doubled
        // rate tells AAC+ from plain AAC (`name_codec`).
        source.decode_next_packet();

        Ok(source)
    }

    /// Name the codec for the rate the last packet decoded at: AAC+ is
    /// AAC that decodes at twice the rate its track declares. Done again
    /// whenever that rate changes, and after a new track.
    fn name_codec(&mut self) {
        if self.named_at_rate == self.sample_rate {
            return;
        }
        self.named_at_rate = self.sample_rate;
        let mut name = codec_type_to_name(self.codec_params.codec);
        if self.codec_params.codec == CODEC_ID_AAC
            && is_aac_plus(
                &self.codec_params,
                self.sample_rate,
                aac::decodes_sbr(self.decoder.as_ref()),
            )
        {
            name = "AAC+".to_string();
        }
        if name != self.codec_name {
            self.codec_name = name;
            *self.label.lock().unwrap_or_else(|e| e.into_inner()) = self.codec_name.clone();
        }
    }

    /// Get the codec name (e.g., "MP3", "Opus", "AAC")
    pub fn codec_name(&self) -> &str {
        &self.codec_name
    }

    /// The codec name, kept up to date while the source is decoded on
    /// another thread: a chained Ogg stream can change codec, and an AAC
    /// stream can move between AAC and AAC+
    pub fn codec_label(&self) -> Arc<Mutex<String>> {
        self.label.clone()
    }

    /// Get the bits per sample, if known
    pub fn bits_per_sample(&self) -> Option<u32> {
        self.bits_per_sample
    }

    /// Get the error slot for checking after stream ends.
    ///
    /// If the stream ended due to an IO or decode error (not clean EOF),
    /// the slot will contain the error message.
    pub fn error_slot(&self) -> Arc<Mutex<Option<String>>> {
        self.last_error.clone()
    }

    /// Get a handle to the decoder stats (frames decoded / errors)
    pub fn decoder_stats(&self) -> Arc<DecoderStats> {
        self.decoder_stats.clone()
    }

    /// Add the length of each decoded packet to `micros`, from here on
    /// (see `StreamBufferReader::decoded_time`)
    pub fn count_decoded_time(&mut self, micros: Arc<AtomicU64>) {
        self.decoded_time = Some(micros);
    }

    /// Get full codec info as a `CodecInfo` struct
    pub fn codec_info(&self) -> CodecInfo {
        CodecInfo {
            codec_name: self.codec_name.clone(),
            channels: self.channels,
            sample_rate: self.sample_rate,
            bits_per_sample: self.bits_per_sample,
            bitrate: None,
        }
    }

    /// Record why the stream ended, for the engine to report
    fn fail(&self, reason: String) -> bool {
        if let Ok(mut err) = self.last_error.lock() {
            *err = Some(reason);
        }
        false
    }

    /// Switch to the stream's new track after `ResetRequired`: a chained
    /// Ogg stream (Icecast Vorbis/Opus stations often start a new one for
    /// every song) has a new serial number and codec setup.
    fn reset_track(&mut self) -> Result<(), RadioError> {
        let (track_id, codec_params, decoder) = open_audio_track(self.format.as_ref())?;
        self.track_id = track_id;
        self.decoder = decoder;
        self.bits_per_sample = codec_params.bits_per_sample;
        self.codec_params = codec_params;
        // Named again once its first packet decodes: an AAC track's name
        // depends on the rate it decodes at
        self.named_at_rate = 0;
        Ok(())
    }

    /// Go on with a new demuxer where the stream stopped for one: every
    /// few fragments of an endless fragmented MP4, and at a new init
    /// segment. The decoder plays on unless the new demuxer's track is set
    /// up otherwise (the station changed its encoding). False when the
    /// stream has ended, or can't be read any further.
    fn restart_demuxer(&mut self) -> bool {
        let format = match self.restart.as_mut().and_then(|restart| restart()) {
            None => return false,
            Some(Ok(format)) => format,
            Some(Err(e)) => return self.fail(e.to_string()),
        };
        self.format = format;
        match audio_track(self.format.as_ref()) {
            Some((id, params)) if same_setup(params, &self.codec_params) => {
                self.track_id = id;
                true
            }
            _ => match self.reset_track() {
                Ok(()) => true,
                Err(e) => self.fail(e.to_string()),
            },
        }
    }

    fn decode_next_packet(&mut self) -> bool {
        use symphonia::core::errors::Error;

        loop {
            match self.format.next_packet() {
                Ok(None) => {
                    if self.restart_demuxer() {
                        continue;
                    }
                    // Clean EOF — stream ended naturally, no error stored
                    return false;
                }
                Ok(Some(packet)) => {
                    if packet.track_id != self.track_id {
                        continue;
                    }

                    match self.decoder.decode(&packet) {
                        // A decoder that is still finding out what the
                        // stream is (AudioToolbox, for a frame or two) has
                        // nothing to play yet, and no format to go by
                        Ok(decoded) if decoded.frames() == 0 => continue,
                        Ok(decoded) => {
                            let spec = decoded.spec();
                            let rate = spec.rate();
                            let channels = spec.channels().count() as u16;
                            if rate == 0 || channels == 0 {
                                return self.fail(format!(
                                    "{INVALID_AUDIO_FORMAT}: {rate} Hz, {channels} channels"
                                ));
                            }
                            self.decoder_stats.record_frame();
                            self.demux_errors = 0;
                            let micros = decoded.frames() as u64 * 1_000_000 / rate as u64;
                            self.decoder_stats.record_audio(packet.data.len(), micros);
                            if let Some(time) = &self.decoded_time {
                                time.fetch_add(micros, Ordering::Relaxed);
                            }

                            // Update sample rate and channels from decoder output —
                            // FDK AAC may change these after SBR/PS processing
                            self.sample_rate = rate;
                            self.channels = channels;

                            let buf = self.sample_buf.get_or_insert_with(Vec::new);
                            decoded.copy_to_vec_interleaved(buf);
                            self.sample_idx = 0;
                            self.name_codec();
                            return true;
                        }
                        Err(Error::DecodeError(_)) => {
                            self.decoder_stats.record_error();
                            continue;
                        }
                        Err(Error::ResetRequired) => {
                            self.decoder.reset();
                            continue;
                        }
                        Err(e) => return self.fail(format!("{}", e)),
                    }
                }
                Err(Error::ResetRequired) => {
                    if let Err(e) = self.reset_track() {
                        return self.fail(e.to_string());
                    }
                }
                Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    if self.restart_demuxer() {
                        continue;
                    }
                    // Clean EOF — stream ended naturally, no error stored
                    return false;
                }
                // Garbage in the stream: skip it, unless nothing but garbage
                // comes. A false sync word can also parse as a header the
                // demuxer doesn't support (an ADTS header for several AAC
                // frames): that is garbage too, not the station's format.
                Err(Error::DecodeError(msg)) | Err(Error::Unsupported(msg)) => {
                    self.decoder_stats.record_error();
                    self.demux_errors += 1;
                    if self.demux_errors >= MAX_DEMUX_ERRORS {
                        return self.fail(format!(
                            "{msg} ({} unreadable frames in a row)",
                            self.demux_errors
                        ));
                    }
                }
                Err(e) => {
                    // IO error or other — likely network failure
                    return self.fail(format!("{}", e));
                }
            }
        }
    }
}

impl Iterator for SymphoniaSource {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(ref buf) = self.sample_buf {
                if self.sample_idx < buf.len() {
                    let sample = buf[self.sample_idx];
                    self.sample_idx += 1;
                    return Some(sample);
                }
            }

            if !self.decode_next_packet() {
                return None;
            }
        }
    }
}

impl Source for SymphoniaSource {
    fn current_span_len(&self) -> Option<usize> {
        // Return the remaining samples in the current decoded packet.
        // This creates span boundaries between packets, allowing rodio to
        // re-query sample_rate()/channels() and reconfigure its resampler.
        // Critical for codecs like HE-AAC where FDK AAC may change the
        // output sample rate after SBR processing kicks in.
        self.sample_buf
            .as_ref()
            .map(|buf| buf.len().saturating_sub(self.sample_idx))
    }

    fn channels(&self) -> NonZero<u16> {
        NonZero::new(self.channels).expect("channels must be non-zero")
    }

    fn sample_rate(&self) -> NonZero<u32> {
        NonZero::new(self.sample_rate).expect("sample_rate must be non-zero")
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// No mock station gets these errors, so `tests/probe_contract.rs`
    /// can't hold their words
    #[test]
    fn the_words_the_radiotrope_api_probe_reads() {
        assert_eq!(NO_AUDIO_TRACK, "No audio track found");
        assert_eq!(UNSUPPORTED_CODEC, "Unsupported codec");
        assert_eq!(INVALID_AUDIO_FORMAT, "Invalid audio format");
    }

    /// Build a minimal valid WAV file in memory
    fn make_wav(sample_rate: u32, channels: u16, samples: &[i16]) -> Vec<u8> {
        let bits_per_sample: u16 = 16;
        let byte_rate = sample_rate * channels as u32 * (bits_per_sample as u32 / 8);
        let block_align = channels * (bits_per_sample / 8);
        let data_size = (samples.len() * 2) as u32;
        let file_size = 36 + data_size;

        let mut buf = Vec::new();
        // RIFF header
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&file_size.to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        // fmt chunk
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes()); // chunk size
        buf.extend_from_slice(&1u16.to_le_bytes()); // PCM format
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits_per_sample.to_le_bytes());
        // data chunk
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_size.to_le_bytes());
        for &s in samples {
            buf.extend_from_slice(&s.to_le_bytes());
        }
        buf
    }

    // --- Basic decoding ---

    #[test]
    fn decode_wav_mono() {
        let samples: Vec<i16> = (0..1000).map(|i| (i % 100 * 100) as i16).collect();
        let wav = make_wav(44100, 1, &samples);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();

        assert_eq!(source.channels().get(), 1);
        assert_eq!(source.sample_rate().get(), 44100);
    }

    #[test]
    fn decode_wav_stereo() {
        let samples: Vec<i16> = (0..2000).map(|i| (i % 200 * 50) as i16).collect();
        let wav = make_wav(48000, 2, &samples);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();

        assert_eq!(source.channels().get(), 2);
        assert_eq!(source.sample_rate().get(), 48000);
    }

    #[test]
    fn decode_wav_8khz() {
        let samples: Vec<i16> = (0..400).map(|i| (i * 50) as i16).collect();
        let wav = make_wav(8000, 1, &samples);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();
        assert_eq!(source.sample_rate().get(), 8000);
        assert_eq!(source.channels().get(), 1);
    }

    #[test]
    fn decode_wav_96khz() {
        let samples: Vec<i16> = (0..1000).map(|i| (i * 10) as i16).collect();
        let wav = make_wav(96000, 2, &samples);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();
        assert_eq!(source.sample_rate().get(), 96000);
    }

    // --- Sample iteration ---

    #[test]
    fn iterate_samples() {
        let samples: Vec<i16> = vec![1000, 2000, 3000, 4000];
        let wav = make_wav(44100, 1, &samples);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();

        let decoded: Vec<f32> = source.collect();
        assert_eq!(decoded.len(), samples.len());
        assert!(decoded.iter().all(|&s| s != 0.0));
    }

    #[test]
    fn iterate_silence() {
        let samples: Vec<i16> = vec![0; 500];
        let wav = make_wav(44100, 1, &samples);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();

        let decoded: Vec<f32> = source.collect();
        assert_eq!(decoded.len(), 500);
        assert!(decoded.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn iterate_full_scale_positive() {
        let samples: Vec<i16> = vec![i16::MAX; 100];
        let wav = make_wav(44100, 1, &samples);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();

        let decoded: Vec<f32> = source.collect();
        assert_eq!(decoded.len(), 100);
        // All samples should be positive and close to 1.0
        assert!(decoded.iter().all(|&s| s > 0.9));
    }

    #[test]
    fn iterate_full_scale_negative() {
        let samples: Vec<i16> = vec![i16::MIN; 100];
        let wav = make_wav(44100, 1, &samples);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();

        let decoded: Vec<f32> = source.collect();
        assert_eq!(decoded.len(), 100);
        // All samples should be negative and close to -1.0
        assert!(decoded.iter().all(|&s| s < -0.9));
    }

    #[test]
    fn iterate_stereo_preserves_sample_count() {
        // 500 frames * 2 channels = 1000 interleaved samples
        let samples: Vec<i16> = (0..1000).map(|i| (i * 10) as i16).collect();
        let wav = make_wav(44100, 2, &samples);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();

        let decoded: Vec<f32> = source.collect();
        assert_eq!(decoded.len(), 1000);
    }

    #[test]
    fn iterate_large_buffer() {
        // 5 seconds of stereo audio
        let num_samples = 44100 * 2 * 5;
        let samples: Vec<i16> = (0..num_samples)
            .map(|i| ((i as f64 * 0.01).sin() * 10000.0) as i16)
            .collect();
        let wav = make_wav(44100, 2, &samples);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();

        let decoded: Vec<f32> = source.collect();
        assert_eq!(decoded.len(), num_samples);
    }

    #[test]
    fn samples_are_in_valid_range() {
        let samples: Vec<i16> = (0..2000)
            .map(|i| ((i as f64 * 0.05).sin() * 30000.0) as i16)
            .collect();
        let wav = make_wav(44100, 1, &samples);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();

        let decoded: Vec<f32> = source.collect();
        for (i, &s) in decoded.iter().enumerate() {
            assert!(
                (-1.0..=1.0).contains(&s),
                "Sample {} out of range: {}",
                i,
                s
            );
        }
    }

    // --- Codec info ---

    #[test]
    fn codec_info_for_wav() {
        let samples: Vec<i16> = vec![0; 100];
        let wav = make_wav(44100, 2, &samples);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();

        let info = source.codec_info();
        assert_eq!(info.channels, 2);
        assert_eq!(info.sample_rate, 44100);
        assert!(!info.codec_name.is_empty());
    }

    #[test]
    fn codec_info_mono_wav() {
        let wav = make_wav(22050, 1, &[0; 100]);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();

        let info = source.codec_info();
        assert_eq!(info.channels, 1);
        assert_eq!(info.sample_rate, 22050);
    }

    #[test]
    fn codec_name_accessor() {
        let wav = make_wav(44100, 1, &[0; 100]);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();
        let name = source.codec_name();
        assert!(!name.is_empty());
        // WAV PCM should be recognized
        assert!(
            name.contains("PCM") || name == "Audio",
            "Unexpected codec name for WAV: {}",
            name
        );
    }

    #[test]
    fn bits_per_sample_wav() {
        let wav = make_wav(44100, 1, &[0; 100]);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();
        // WAV PCM 16-bit should report bits_per_sample
        if let Some(bps) = source.bits_per_sample() {
            assert_eq!(bps, 16);
        }
        // (Some symphonia versions may not report it; either way shouldn't crash)
    }

    #[test]
    fn codec_info_matches_accessors() {
        let wav = make_wav(48000, 2, &[0; 200]);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();

        let info = source.codec_info();
        assert_eq!(info.codec_name, source.codec_name());
        assert_eq!(info.channels, source.channels().get());
        assert_eq!(info.sample_rate, source.sample_rate().get());
        assert_eq!(info.bits_per_sample, source.bits_per_sample());
    }

    // --- codec_type_to_name ---

    #[test]
    fn codec_name_lookup() {
        use symphonia::core::codecs::audio::well_known::*;
        assert_eq!(codec_type_to_name(CODEC_ID_MP3), "MP3");
        assert_eq!(codec_type_to_name(CODEC_ID_AAC), "AAC");
        assert_eq!(codec_type_to_name(CODEC_ID_OPUS), "Opus");
        assert_eq!(codec_type_to_name(CODEC_ID_FLAC), "FLAC");
        assert_eq!(codec_type_to_name(CODEC_ID_VORBIS), "Vorbis");
    }

    #[test]
    fn codec_name_pcm_variants() {
        use symphonia::core::codecs::audio::well_known::*;
        assert_eq!(codec_type_to_name(CODEC_ID_PCM_U8), "PCM 8-bit");
        assert_eq!(codec_type_to_name(CODEC_ID_PCM_S16LE), "PCM 16-bit");
        assert_eq!(codec_type_to_name(CODEC_ID_PCM_S16BE), "PCM 16-bit");
        assert_eq!(codec_type_to_name(CODEC_ID_PCM_S24LE), "PCM 24-bit");
        assert_eq!(codec_type_to_name(CODEC_ID_PCM_S24BE), "PCM 24-bit");
        assert_eq!(codec_type_to_name(CODEC_ID_PCM_S32LE), "PCM 32-bit");
        assert_eq!(codec_type_to_name(CODEC_ID_PCM_S32BE), "PCM 32-bit");
        assert_eq!(codec_type_to_name(CODEC_ID_PCM_F32LE), "PCM 32-bit Float");
        assert_eq!(codec_type_to_name(CODEC_ID_PCM_F32BE), "PCM 32-bit Float");
        assert_eq!(codec_type_to_name(CODEC_ID_PCM_F64LE), "PCM 64-bit Float");
        assert_eq!(codec_type_to_name(CODEC_ID_PCM_F64BE), "PCM 64-bit Float");
        assert_eq!(codec_type_to_name(CODEC_ID_PCM_ALAW), "PCM A-law");
        assert_eq!(codec_type_to_name(CODEC_ID_PCM_MULAW), "PCM u-law");
    }

    #[test]
    fn codec_name_alac() {
        use symphonia::core::codecs::audio::well_known::*;
        assert_eq!(codec_type_to_name(CODEC_ID_ALAC), "ALAC");
    }

    #[test]
    fn codec_name_unknown_returns_audio() {
        use symphonia::core::codecs::audio::CODEC_ID_NULL_AUDIO;
        assert_eq!(codec_type_to_name(CODEC_ID_NULL_AUDIO), "Audio");
    }

    // --- Error paths ---

    #[test]
    fn error_on_invalid_data() {
        let result = SymphoniaSource::new(Cursor::new(vec![0u8; 100]));
        assert!(result.is_err());
    }

    #[test]
    fn error_on_empty_data() {
        let result = SymphoniaSource::new(Cursor::new(Vec::<u8>::new()));
        assert!(result.is_err());
    }

    #[test]
    fn error_on_single_byte() {
        let result = SymphoniaSource::new(Cursor::new(vec![0xFF]));
        assert!(result.is_err());
    }

    #[test]
    fn error_on_truncated_wav_header() {
        // Valid RIFF header start but truncated
        let mut buf = Vec::new();
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&100u32.to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        // Missing fmt chunk
        let result = SymphoniaSource::new(Cursor::new(buf));
        assert!(result.is_err());
    }

    #[test]
    fn error_on_random_bytes() {
        let random_data: Vec<u8> = (0..1024).map(|i| (i * 7 % 256) as u8).collect();
        let result = SymphoniaSource::new(Cursor::new(random_data));
        assert!(result.is_err());
    }

    #[test]
    fn error_message_is_descriptive() {
        let result = SymphoniaSource::new(Cursor::new(vec![0u8; 50]));
        match result {
            Err(RadioError::Decode(msg)) => {
                assert!(!msg.is_empty(), "Error message should not be empty");
            }
            Err(other) => {
                // Any RadioError variant is acceptable
                let msg = format!("{}", other);
                assert!(!msg.is_empty());
            }
            Ok(_) => panic!("Expected an error for invalid data"),
        }
    }

    // --- Source trait ---

    #[test]
    fn current_span_len_returns_remaining_samples() {
        let wav = make_wav(44100, 1, &[0; 100]);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();
        // After pre-decode, span length is the remaining samples in the decoded buffer
        let span = source.current_span_len();
        assert!(span.is_some(), "Should have a span after pre-decode");
        assert!(span.unwrap() > 0, "Span should be non-empty");
    }

    #[test]
    fn total_duration_is_none() {
        let samples: Vec<i16> = vec![0; 100];
        let wav = make_wav(44100, 1, &samples);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();
        assert!(source.total_duration().is_none());
    }

    // --- Format hints ---

    #[test]
    fn new_with_hint_wav() {
        let wav = make_wav(44100, 1, &[0; 100]);
        let source = SymphoniaSource::new_with_hint(Cursor::new(wav), Some("wav")).unwrap();
        assert_eq!(source.channels().get(), 1);
    }

    #[test]
    fn new_with_hint_none_same_as_new() {
        let samples: Vec<i16> = (0..500).map(|i| (i * 20) as i16).collect();
        let wav1 = make_wav(44100, 1, &samples);
        let wav2 = wav1.clone();

        let source1 = SymphoniaSource::new(Cursor::new(wav1)).unwrap();
        let source2 = SymphoniaSource::new_with_hint(Cursor::new(wav2), None).unwrap();

        assert_eq!(source1.channels(), source2.channels());
        assert_eq!(source1.sample_rate(), source2.sample_rate());
        assert_eq!(source1.codec_name(), source2.codec_name());
    }

    #[test]
    fn wrong_hint_still_decodes_wav() {
        // WAV is self-describing enough that wrong hints may still work
        let wav = make_wav(44100, 1, &[0; 100]);
        // Even with a wrong hint, symphonia may auto-detect
        let result = SymphoniaSource::new_with_hint(Cursor::new(wav), Some("mp3"));
        // Either succeeds (probe overrides) or fails with decode error - both are valid
        if let Ok(source) = result {
            assert_eq!(source.channels().get(), 1);
        }
    }

    // --- create_codec_registry ---

    #[test]
    fn codec_registry_creation_does_not_panic() {
        let _registry = create_codec_registry();
    }

    // --- Iterator exhaustion ---

    #[test]
    fn iterator_returns_none_after_exhaustion() {
        let wav = make_wav(44100, 1, &[1000; 10]);
        let mut source = SymphoniaSource::new(Cursor::new(wav)).unwrap();

        // Consume all samples
        while source.next().is_some() {}

        // After exhaustion, should consistently return None
        assert!(source.next().is_none());
        assert!(source.next().is_none());
    }

    #[test]
    fn very_short_file_one_sample() {
        let wav = make_wav(44100, 1, &[5000]);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();
        let decoded: Vec<f32> = source.collect();
        assert_eq!(decoded.len(), 1);
    }

    // --- Probe timeout ---

    /// A reader that blocks forever on reads, simulating a hanging probe
    struct BlockingReader;

    impl std::io::Read for BlockingReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            std::thread::sleep(Duration::from_secs(60));
            Ok(0)
        }
    }

    impl std::io::Seek for BlockingReader {
        fn seek(&mut self, _pos: std::io::SeekFrom) -> std::io::Result<u64> {
            Ok(0)
        }
    }

    #[test]
    fn probe_timeout_on_blocking_reader() {
        // This should timeout rather than hang forever
        // We use a short PROBE_TIMEOUT_SECS (10s from config), but this test
        // verifies the mechanism works. The blocking reader never returns data,
        // so probe can never complete.
        let start = std::time::Instant::now();
        let result = SymphoniaSource::new(BlockingReader);
        let elapsed = start.elapsed();

        match result {
            Err(RadioError::Timeout(msg)) => {
                assert!(msg.contains("timed out"));
            }
            Err(_) => {
                // Probe might fail before timeout if it detects no data
                // That's also acceptable
            }
            Ok(_) => panic!("Expected error for blocking reader"),
        }
        // Should complete within PROBE_TIMEOUT + some margin, not 60s
        assert!(
            elapsed.as_secs() < 30,
            "Probe should timeout, not block for {:?}",
            elapsed
        );
    }

    /// A reader that returns data slowly, one byte at a time with delays
    struct SlowReader {
        data: Vec<u8>,
        pos: usize,
    }

    impl SlowReader {
        fn new(data: Vec<u8>) -> Self {
            Self { data, pos: 0 }
        }
    }

    impl std::io::Read for SlowReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            std::thread::sleep(Duration::from_millis(10));
            let n = std::cmp::min(buf.len(), self.data.len() - self.pos).min(1);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    impl std::io::Seek for SlowReader {
        fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
            match pos {
                std::io::SeekFrom::Start(p) => self.pos = p as usize,
                std::io::SeekFrom::Current(p) => {
                    self.pos = (self.pos as i64 + p) as usize;
                }
                std::io::SeekFrom::End(p) => {
                    self.pos = (self.data.len() as i64 + p) as usize;
                }
            }
            Ok(self.pos as u64)
        }
    }

    #[test]
    fn probe_succeeds_with_slow_but_valid_reader() {
        // A slow reader with valid WAV data should still succeed
        let samples: Vec<i16> = vec![0; 100];
        let wav = make_wav(44100, 1, &samples);
        let slow = SlowReader::new(wav);

        let result = SymphoniaSource::new(slow);
        // Either succeeds (probe completes in time) or times out for very slow reads
        // Both are valid outcomes
        if let Ok(source) = result {
            assert_eq!(source.channels().get(), 1);
        }
    }

    #[test]
    fn probe_disconnect_handled() {
        // Test that we handle the case where the probe thread panics/disconnects
        // We can't easily force a panic, but we can verify the error path exists
        // by checking that invalid data doesn't hang
        let result = SymphoniaSource::new(Cursor::new(vec![0xFF; 10]));
        assert!(result.is_err());
    }

    #[test]
    fn probe_timeout_valid_wav_still_works() {
        // Ensure the timeout mechanism doesn't break normal decoding
        let samples: Vec<i16> = (0..2000).map(|i| (i * 10) as i16).collect();
        let wav = make_wav(44100, 2, &samples);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();

        assert_eq!(source.channels().get(), 2);
        assert_eq!(source.sample_rate().get(), 44100);
        let decoded: Vec<f32> = source.collect();
        assert_eq!(decoded.len(), 2000);
    }

    #[test]
    fn multiple_sequential_probes_work() {
        // Verify probing multiple files in sequence doesn't leak threads or break
        for i in 0..10 {
            let samples: Vec<i16> = (0..100).map(|j| ((i + j) * 50) as i16).collect();
            let wav = make_wav(44100, 1, &samples);
            let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();
            assert_eq!(source.channels().get(), 1);
            let decoded: Vec<f32> = source.collect();
            assert_eq!(decoded.len(), 100);
        }
    }

    #[test]
    fn multiple_sequential_errors_dont_leak() {
        // Verify that repeated probe failures don't accumulate resources
        for _ in 0..20 {
            let result = SymphoniaSource::new(Cursor::new(vec![0u8; 50]));
            assert!(result.is_err());
        }
    }

    #[test]
    fn error_variant_is_decode_for_invalid_data() {
        let result = SymphoniaSource::new(Cursor::new(vec![0u8; 100]));
        match result {
            Err(RadioError::Decode(msg)) => {
                assert!(
                    msg.contains("Probe error"),
                    "Expected probe error, got: {}",
                    msg
                );
            }
            Err(RadioError::Timeout(_)) => {
                // Also acceptable — the probe may time out on junk data
            }
            Err(other) => {
                panic!("Expected Decode or Timeout error, got: {:?}", other);
            }
            Ok(_) => panic!("Expected error for invalid data"),
        }
    }

    #[test]
    fn error_variant_is_timeout_for_blocking() {
        // BlockingReader should specifically produce a Timeout error
        let result = SymphoniaSource::new(BlockingReader);
        match result {
            Err(RadioError::Timeout(msg)) => {
                assert!(
                    msg.contains("timed out"),
                    "Timeout message should mention 'timed out': {}",
                    msg
                );
                assert!(
                    msg.contains("10"),
                    "Timeout message should mention timeout duration: {}",
                    msg
                );
            }
            Err(_) => {
                // Acceptable: probe might fail with a different error before timeout
            }
            Ok(_) => panic!("Expected error for blocking reader"),
        }
    }

    #[test]
    fn probe_timeout_does_not_block_subsequent_probes() {
        // After a blocking probe times out, a normal probe should still work
        let start = std::time::Instant::now();
        let _ = SymphoniaSource::new(BlockingReader);
        let timeout_elapsed = start.elapsed();

        // Now probe a normal WAV — should work immediately
        let wav = make_wav(44100, 1, &[0; 100]);
        let normal_start = std::time::Instant::now();
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();
        let normal_elapsed = normal_start.elapsed();

        assert_eq!(source.channels().get(), 1);
        // Normal probe should be fast (under 1s), not blocked by the abandoned thread
        assert!(
            normal_elapsed.as_secs() < 2,
            "Normal probe after timeout took {:?} (timeout was {:?})",
            normal_elapsed,
            timeout_elapsed
        );
    }

    /// A reader that returns EOF immediately (no data at all)
    struct EmptyReader;

    impl std::io::Read for EmptyReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Ok(0)
        }
    }

    impl std::io::Seek for EmptyReader {
        fn seek(&mut self, _pos: std::io::SeekFrom) -> std::io::Result<u64> {
            Ok(0)
        }
    }

    #[test]
    fn probe_empty_reader_fails_fast() {
        let start = std::time::Instant::now();
        let result = SymphoniaSource::new(EmptyReader);
        let elapsed = start.elapsed();

        assert!(result.is_err());
        // Should fail fast, not wait for timeout
        assert!(
            elapsed.as_secs() < 5,
            "Empty reader should fail fast, took {:?}",
            elapsed
        );
    }

    /// A reader that returns an IO error on every read
    struct ErrorReader;

    impl std::io::Read for ErrorReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "simulated network error",
            ))
        }
    }

    impl std::io::Seek for ErrorReader {
        fn seek(&mut self, _pos: std::io::SeekFrom) -> std::io::Result<u64> {
            Ok(0)
        }
    }

    #[test]
    fn probe_error_reader_fails_fast() {
        let start = std::time::Instant::now();
        let result = SymphoniaSource::new(ErrorReader);
        let elapsed = start.elapsed();

        assert!(result.is_err());
        // IO errors should cause probe to fail quickly, not hang
        assert!(
            elapsed.as_secs() < 5,
            "Error reader should fail fast, took {:?}",
            elapsed
        );
    }

    // --- Error slot (stream error propagation) ---

    /// A reader that serves valid data then returns an IO error after a threshold,
    /// simulating a network drop mid-stream.
    struct FailAfterReader {
        inner: Cursor<Vec<u8>>,
        bytes_read: usize,
        fail_after: usize,
    }

    impl FailAfterReader {
        fn new(data: Vec<u8>, fail_after: usize) -> Self {
            Self {
                inner: Cursor::new(data),
                bytes_read: 0,
                fail_after,
            }
        }
    }

    impl std::io::Read for FailAfterReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.bytes_read >= self.fail_after {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "simulated network failure",
                ));
            }
            let n = self.inner.read(buf)?;
            self.bytes_read += n;
            Ok(n)
        }
    }

    impl std::io::Seek for FailAfterReader {
        fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    #[test]
    fn error_slot_none_for_clean_eof() {
        // Normal WAV that plays to completion — error slot should stay None
        let samples: Vec<i16> = (0..500).map(|i| (i * 20) as i16).collect();
        let wav = make_wav(44100, 1, &samples);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();
        let error_slot = source.error_slot();

        // Consume all samples
        let decoded: Vec<f32> = source.collect();
        assert_eq!(decoded.len(), 500);

        // Error slot should be None — clean EOF
        let err = error_slot.lock().unwrap();
        assert!(
            err.is_none(),
            "Error slot should be None for clean EOF, got: {:?}",
            *err
        );
    }

    #[test]
    fn error_slot_populated_on_io_error() {
        // Create a 1-second WAV (large enough for probe to succeed)
        let samples: Vec<i16> = (0..44100)
            .map(|i| ((i as f32 * 0.1).sin() * 10000.0) as i16)
            .collect();
        let wav = make_wav(44100, 1, &samples);

        // Fail after 5000 bytes (probe reads ~44 byte header, then decode reads audio)
        let reader = FailAfterReader::new(wav, 5000);
        let source = SymphoniaSource::new(reader).unwrap();
        let error_slot = source.error_slot();

        // Consume samples until the reader fails
        let decoded: Vec<f32> = source.collect();
        // Should get some samples before failure (not all 44100)
        assert!(
            decoded.len() < 44100,
            "Should not get all samples, got {}",
            decoded.len()
        );

        // Error slot should contain the IO error
        let err = error_slot.lock().unwrap();
        assert!(
            err.is_some(),
            "Error slot should be populated after IO error"
        );
        let msg = err.as_ref().unwrap();
        assert!(!msg.is_empty(), "Error message should not be empty");
    }

    #[test]
    fn error_slot_is_separate_per_source() {
        let wav1 = make_wav(44100, 1, &[0; 100]);
        let wav2 = make_wav(44100, 1, &[0; 100]);

        let source1 = SymphoniaSource::new(Cursor::new(wav1)).unwrap();
        let source2 = SymphoniaSource::new(Cursor::new(wav2)).unwrap();

        let slot1 = source1.error_slot();
        let slot2 = source2.error_slot();

        // Different sources should have independent error slots
        assert!(!Arc::ptr_eq(&slot1, &slot2));
    }

    #[test]
    fn error_slot_accessible_after_source_dropped() {
        let samples: Vec<i16> = (0..44100)
            .map(|i| ((i as f32 * 0.1).sin() * 10000.0) as i16)
            .collect();
        let wav = make_wav(44100, 1, &samples);
        let reader = FailAfterReader::new(wav, 5000);
        let source = SymphoniaSource::new(reader).unwrap();
        let error_slot = source.error_slot();

        // Consume and drop source
        let _: Vec<f32> = source.collect();

        // Error slot should still be readable after source is dropped
        let err = error_slot.lock().unwrap();
        // Should have an error because FailAfterReader failed
        assert!(err.is_some());
    }

    #[test]
    fn error_reader_populates_error_slot() {
        // ErrorReader returns io::Error on every read — probe will fail
        // but let's test with a reader that fails during decode, not probe
        let samples: Vec<i16> = (0..44100)
            .map(|i| ((i as f32 * 0.1).sin() * 10000.0) as i16)
            .collect();
        let wav = make_wav(44100, 1, &samples);

        // Fail after 200 bytes — may or may not be enough for probe
        let reader = FailAfterReader::new(wav, 200);
        match SymphoniaSource::new(reader) {
            Ok(source) => {
                let error_slot = source.error_slot();
                let _: Vec<f32> = source.collect();
                // If probe succeeded, decode should have hit the error
                let err = error_slot.lock().unwrap();
                assert!(err.is_some(), "Should have error after reader failure");
            }
            Err(_) => {
                // Probe itself failed — that's also valid for very early failures
            }
        }
    }

    // --- DecoderStats ---

    #[test]
    fn decoder_stats_increments_on_valid_wav() {
        let samples: Vec<i16> = (0..1000).map(|i| (i * 10) as i16).collect();
        let wav = make_wav(44100, 1, &samples);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();
        let stats = source.decoder_stats();

        let _: Vec<f32> = source.collect();

        let (packets, errors) = stats.snapshot();
        assert!(packets > 0, "Should have decoded at least one frame");
        assert_eq!(errors, 0, "Should have no decode errors on valid WAV");
    }

    #[test]
    fn decoder_stats_accessor_returns_shared_arc() {
        let wav = make_wav(44100, 1, &[0; 100]);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();
        let s1 = source.decoder_stats();
        let s2 = source.decoder_stats();
        assert!(Arc::ptr_eq(&s1, &s2));
    }

    #[test]
    fn decoder_stats_one_frame_after_construction() {
        // Construction pre-decodes one frame to discover actual output sample rate
        let wav = make_wav(44100, 1, &[0; 100]);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();
        let stats = source.decoder_stats();
        let (frames, errors) = stats.snapshot();
        assert_eq!(frames, 1, "Pre-decode should have decoded one frame");
        assert_eq!(errors, 0);
    }

    #[test]
    fn alternating_positive_negative() {
        let samples: Vec<i16> = (0..200)
            .map(|i| if i % 2 == 0 { 10000 } else { -10000 })
            .collect();
        let wav = make_wav(44100, 1, &samples);
        let source = SymphoniaSource::new(Cursor::new(wav)).unwrap();

        let decoded: Vec<f32> = source.collect();
        assert_eq!(decoded.len(), 200);

        // Check alternating pattern is preserved
        for (i, &sample) in decoded.iter().enumerate() {
            if i % 2 == 0 {
                assert!(sample > 0.0, "Even sample {} should be positive", i);
            } else {
                assert!(sample < 0.0, "Odd sample {} should be negative", i);
            }
        }
    }

    // --- Fragmented MP4: HLS with an init segment (`#EXT-X-MAP`) ---

    mod fmp4 {
        use super::*;
        use crate::stream::fmp4_fixture::{init_segment, media_segment, Track};

        /// AAC-LC, 48 kHz stereo
        const CONFIG: [u8; 2] = [0x11, 0x90];

        #[test]
        fn an_aac_track_without_the_sl_config_is_read() {
            // Stations' packagers leave the SLConfigDescriptor out of the
            // `esds`, though the standard asks for one. Symphonia refused
            // the whole stream for it ("missing sl config descriptor").
            let frames: [&[u8]; 4] = [&[1; 300], &[2; 310], &[3; 290], &[4; 305]];
            for sl_config in [false, true] {
                let track = Track::Aac {
                    config: &CONFIG,
                    sl_config,
                };
                let stream = [
                    init_segment(track, 48_000, 2, 1024),
                    media_segment(1, 0, &frames[..2], &[]),
                    media_segment(2, 2048, &frames[2..], &[]),
                ]
                .concat();
                let mut format = start_probe(Cursor::new(stream), Some("mp4".to_string()))
                    .unwrap()
                    .recv()
                    .unwrap()
                    .unwrap_or_else(|e| panic!("SL config {sl_config}: {e}"));
                let Some(CodecParameters::Audio(params)) = &format.tracks()[0].codec_params else {
                    panic!("no audio track");
                };
                assert_eq!(params.codec, CODEC_ID_AAC);
                assert_eq!(params.sample_rate, Some(48_000));
                // The AudioSpecificConfig, which the AAC decoders start from
                assert_eq!(params.extra_data.as_deref(), Some(&CONFIG[..]));

                // The frames of both segments, as they are and in order
                let mut packets = Vec::new();
                while let Ok(Some(packet)) = format.next_packet() {
                    packets.push((packet.pts.get(), packet.data.to_vec()));
                }
                let expected: Vec<(i64, Vec<u8>)> = frames
                    .iter()
                    .enumerate()
                    .map(|(n, frame)| (n as i64 * 1024, frame.to_vec()))
                    .collect();
                assert_eq!(packets, expected, "SL config {sl_config}");
            }
        }

        #[test]
        fn a_codec_that_is_not_decoded_is_named() {
            let stream = [
                init_segment(Track::Ac3, 48_000, 2, 1536),
                media_segment(1, 0, &[&[0; 400]], &[]),
            ]
            .concat();
            let error = SymphoniaSource::new_with_hint(Cursor::new(stream), Some("mp4"))
                .err()
                .expect("AC-3 is not decoded")
                .to_string();
            assert!(error.contains("Unsupported codec: AC-3"), "{error}");
        }
    }

    // --- Stream changes mid-playback ---

    /// `secs` of a 440 Hz stereo tone at 48 kHz, as Ogg Opus
    fn ogg_opus_tone(secs: f32) -> Vec<u8> {
        let frames = (48_000.0 * secs) as usize;
        let samples: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let v = (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.3;
                [v, v]
            })
            .collect();
        crate::audio::recording::encode_ogg_opus(48_000, 2, &samples)
    }

    #[test]
    fn chained_ogg_plays_through_the_song_change() {
        // Icecast Ogg stations start a new logical stream (new serial,
        // new headers) at each song; symphonia reports ResetRequired there
        // (each encode picks its own serial number)
        let chained = [ogg_opus_tone(0.5), ogg_opus_tone(0.5)].concat();

        let source = SymphoniaSource::new_with_hint(Cursor::new(chained), Some("ogg")).unwrap();
        let error_slot = source.error_slot();
        let samples = source.count();
        let secs = samples as f32 / 2.0 / 48_000.0;
        assert!(
            error_slot.lock().unwrap().is_none(),
            "stream ended with an error: {:?}",
            error_slot.lock().unwrap()
        );
        assert!(
            secs > 0.9,
            "only {secs:.2} s decoded: stopped at the song change"
        );
    }

    #[test]
    fn zero_sample_rate_is_an_error_not_a_panic() {
        // rodio needs a non-zero rate and channel count; the equalizer
        // panics on zero when the engine builds the chain
        let wav = make_wav(0, 1, &[0i16; 1000]);
        let result = SymphoniaSource::new(Cursor::new(wav));
        assert!(result.is_err());
    }

    // --- AAC and AAC+ ---

    mod aac_plus {
        use super::*;
        use symphonia::core::codecs::audio::AudioCodecParameters;

        /// The AAC profiles the test streams are encoded in
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum AudioObjectType {
            Mpeg4LowComplexity,
            Mpeg4HeAac,
            Mpeg4HeAacV2,
        }

        /// Every test stream, as (profile, bit rate, rate, stereo). Each is
        /// a file in `tests/fixtures/aac`, so that every system decodes the
        /// same bytes, Windows ARM64 too, where FDK's encoder doesn't build.
        #[cfg(not(all(windows, target_arch = "aarch64")))]
        const FIXTURES: &[(AudioObjectType, u32, u32, bool)] = &[
            (AudioObjectType::Mpeg4LowComplexity, 128_000, 44_100, true),
            (AudioObjectType::Mpeg4LowComplexity, 128_000, 48_000, true),
            (AudioObjectType::Mpeg4LowComplexity, 64_000, 32_000, false),
            (AudioObjectType::Mpeg4LowComplexity, 64_000, 22_050, true),
            (AudioObjectType::Mpeg4LowComplexity, 32_000, 22_050, false),
            (AudioObjectType::Mpeg4LowComplexity, 32_000, 16_000, false),
            (AudioObjectType::Mpeg4LowComplexity, 16_000, 8_000, false),
            (AudioObjectType::Mpeg4LowComplexity, 128_000, 96_000, true),
            (AudioObjectType::Mpeg4HeAac, 64_000, 44_100, true),
            (AudioObjectType::Mpeg4HeAac, 32_000, 44_100, false),
            (AudioObjectType::Mpeg4HeAac, 48_000, 48_000, true),
            (AudioObjectType::Mpeg4HeAac, 32_000, 32_000, true),
            (AudioObjectType::Mpeg4HeAac, 64_000, 96_000, true),
            (AudioObjectType::Mpeg4HeAacV2, 32_000, 44_100, true),
        ];

        /// The file a test stream is kept in
        fn fixture_name(
            object_type: AudioObjectType,
            bit_rate: u32,
            rate: u32,
            stereo: bool,
        ) -> String {
            let profile = match object_type {
                AudioObjectType::Mpeg4LowComplexity => "lc",
                AudioObjectType::Mpeg4HeAac => "he",
                AudioObjectType::Mpeg4HeAacV2 => "hev2",
            };
            let channels = if stereo { "stereo" } else { "mono" };
            format!("{profile}-{}k-{rate}-{channels}.aac", bit_rate / 1000)
        }

        fn fixture_path(name: &str) -> std::path::PathBuf {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/aac")
                .join(name)
        }

        /// Stereo test audio: tones across the band, different left and right
        #[cfg(not(all(windows, target_arch = "aarch64")))]
        fn music(rate: u32, secs: f32) -> Vec<i16> {
            (0..(rate as f32 * secs) as usize)
                .flat_map(|i| {
                    let t = i as f32 / rate as f32;
                    let tone = |f: f32| (2.0 * std::f32::consts::PI * f * t).sin();
                    let band = (tone(220.0) + tone(1760.0) + tone(5000.0) + tone(9000.0)) / 6.0;
                    [band + tone(330.0) / 5.0, band + tone(660.0) / 5.0]
                })
                .map(|s| (s * 20000.0) as i16)
                .collect()
        }

        /// Test audio encoded by FDK as ADTS, the way ICY stations and HLS
        /// TS segments send AAC. Like them, it signals SBR and PS only
        /// inside the frames: every ADTS header says AAC-LC.
        ///
        /// Read from its file in `tests/fixtures/aac`. A stream with no
        /// file is a failure that names the file: see `FIXTURES`.
        fn adts(object_type: AudioObjectType, bit_rate: u32, rate: u32, stereo: bool) -> Vec<u8> {
            let name = fixture_name(object_type, bit_rate, rate, stereo);
            std::fs::read(fixture_path(&name)).unwrap_or_else(|error| {
                panic!("tests/fixtures/aac/{name}: {error} (add it to FIXTURES and run write_aac_fixtures)")
            })
        }

        /// The test audio, encoded by the `fdk-aac` crate. Not on Windows
        /// ARM64: FDK doesn't build with MSVC there (see Cargo.toml).
        #[cfg(not(all(windows, target_arch = "aarch64")))]
        fn encode(object_type: AudioObjectType, bit_rate: u32, rate: u32, stereo: bool) -> Vec<u8> {
            use fdk_aac::enc::{BitRate, ChannelMode, Encoder, EncoderParams, Transport};
            let object_type = match object_type {
                AudioObjectType::Mpeg4LowComplexity => {
                    fdk_aac::enc::AudioObjectType::Mpeg4LowComplexity
                }
                AudioObjectType::Mpeg4HeAac => fdk_aac::enc::AudioObjectType::Mpeg4HeAac,
                AudioObjectType::Mpeg4HeAacV2 => fdk_aac::enc::AudioObjectType::Mpeg4HeAacV2,
            };
            let encoder = Encoder::new(EncoderParams {
                bit_rate: BitRate::Cbr(bit_rate),
                sample_rate: rate,
                transport: Transport::Adts,
                channels: if stereo {
                    ChannelMode::Stereo
                } else {
                    ChannelMode::Mono
                },
                audio_object_type: object_type,
            })
            .unwrap();
            let mut pcm = music(rate, 1.5);
            if !stereo {
                pcm = pcm.into_iter().step_by(2).collect();
            }
            let mut stream = Vec::new();
            let mut out = [0u8; 8192];
            let mut at = 0;
            while at < pcm.len() {
                let end = (at + 4096).min(pcm.len());
                let encoded = encoder.encode(&pcm[at..end], &mut out).unwrap();
                stream.extend_from_slice(&out[..encoded.output_size]);
                at += encoded.input_consumed.max(1);
            }
            stream
        }

        /// Writes the files of `FIXTURES`:
        /// `cargo test -p radiotrope write_aac_fixtures -- --ignored`
        #[cfg(not(all(windows, target_arch = "aarch64")))]
        #[test]
        #[ignore = "writes the test streams into tests/fixtures/aac"]
        fn write_aac_fixtures() {
            for &(object_type, bit_rate, rate, stereo) in FIXTURES {
                let path = fixture_path(&fixture_name(object_type, bit_rate, rate, stereo));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, encode(object_type, bit_rate, rate, stereo)).unwrap();
            }
        }

        /// The files are what the encoder makes: the tests on a system
        /// without the encoder decode the same streams. On Linux, where
        /// the files are written: the test audio is made with `sin`, which
        /// is not the same to the last bit on every system (on macOS the
        /// encoder's output differs), and one system is enough to tell
        /// that the files are up to date.
        #[cfg(target_os = "linux")]
        #[test]
        fn the_fixtures_are_what_the_encoder_makes() {
            for &(object_type, bit_rate, rate, stereo) in FIXTURES {
                let name = fixture_name(object_type, bit_rate, rate, stereo);
                assert!(
                    adts(object_type, bit_rate, rate, stereo)
                        == encode(object_type, bit_rate, rate, stereo),
                    "{name} is not what the encoder makes: run write_aac_fixtures"
                );
            }
        }

        /// `stream` from its `n`-th ADTS frame on, as when tuning in to a
        /// station that is already playing
        fn from_frame(stream: &[u8], n: usize) -> Vec<u8> {
            let mut at = 0;
            for _ in 0..n {
                let header = &stream[at..at + 7];
                at += ((header[3] as usize & 0x03) << 11)
                    | ((header[4] as usize) << 3)
                    | (header[5] as usize >> 5);
            }
            stream[at..].to_vec()
        }

        fn open(stream: Vec<u8>) -> CodecInfo {
            SymphoniaSource::new_with_hint(Cursor::new(stream), Some("aac"))
                .unwrap()
                .codec_info()
        }

        /// Whether AAC+ plays in full here: on macOS always (AudioToolbox),
        /// on Windows with Media Foundation, elsewhere if the system has a
        /// libfdk-aac with HE-AAC. The tests that need it pass without it,
        /// saying so (and CI fails on that where it must run).
        fn he_aac_plays() -> bool {
            let plays = aac::aac_decoder().decodes_he_aac();
            if !plays {
                eprintln!(
                    "skipped: no AAC+ decoder (no Media Foundation or libfdk-aac with HE-AAC on this system)"
                );
            }
            plays
        }

        /// `stream` as a system without libfdk-aac plays it
        fn open_built_in(stream: Vec<u8>) -> SymphoniaSource {
            open_with(aac::AacDecoderKind::BuiltIn, stream)
        }

        /// `stream` played with the decoder `kind`, which the system must
        /// have. The decoder is made on this thread: `with_decoder` covers
        /// only this thread, and `new_with_hint` opens on another.
        fn open_with(kind: aac::AacDecoderKind, stream: Vec<u8>) -> SymphoniaSource {
            open_with_hint(kind, stream, "aac")
        }

        /// [`open_with`], for a stream in the format `hint` names
        fn open_with_hint(
            kind: aac::AacDecoderKind,
            stream: Vec<u8>,
            hint: &str,
        ) -> SymphoniaSource {
            let format = start_probe(Cursor::new(stream), Some(hint.to_string()))
                .unwrap()
                .recv()
                .unwrap()
                .unwrap();
            aac::with_decoder(kind, || SymphoniaSource::from_probed(format)).unwrap()
        }

        /// How closely `other` follows `reference` (both one channel): the
        /// lag of `other` (in samples, within a frame of AAC+ either way)
        /// at which the two line up best, and the signal-to-noise ratio
        /// in dB at that lag, over the middle half of `reference`.
        ///
        /// The best lag is the one with the least difference, not the most
        /// correlation: the test audio repeats every 0.1 s, so at 32 kHz
        /// and below two lags a period apart are both in reach, and they
        /// correlate alike. Only at the true one are the samples the same
        /// (by correlation, 8 kHz came out at 11 dB for 84).
        #[cfg(any(windows, feature = "system-fdk"))]
        fn aligned_snr(reference: &[f32], other: &[f32]) -> (isize, f32) {
            const MOST_LAG: isize = 2048;
            let window = reference.len() / 4..reference.len() * 3 / 4;
            // The pairs in `window` at `lag` that `other` reaches: how
            // many, their signal and their noise
            let powers = |lag: isize, window: std::ops::Range<usize>| {
                window
                    .filter_map(|i| {
                        let j = usize::try_from(i as isize + lag).ok()?;
                        Some((reference[i], *other.get(j)?))
                    })
                    .fold((0usize, 0.0f64, 0.0f64), |(count, s, n), (r, o)| {
                        let (r, o) = (f64::from(r), f64::from(o));
                        (count + 1, s + r * r, n + (r - o) * (r - o))
                    })
            };
            // The lag from the start of the window only (it is the same
            // all through), and only among lags with every pair, or a
            // lag with fewer would have less noise
            let search = window.start..(window.start + 8192).min(window.end);
            let (lag, _) = (-MOST_LAG..=MOST_LAG)
                .filter_map(|lag| {
                    let (count, _, noise) = powers(lag, search.clone());
                    (count == search.len()).then_some((lag, noise))
                })
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .expect("audio longer than the lags tried");
            let (_, signal, noise) = powers(lag, window);
            let snr = 10.0 * (signal / noise.max(f64::MIN_POSITIVE)).log10();
            (lag, snr as f32)
        }

        /// The first channel of interleaved `samples`
        #[cfg(any(windows, feature = "system-fdk"))]
        fn first_channel(samples: &[f32], channels: u16) -> Vec<f32> {
            samples.iter().step_by(channels as usize).copied().collect()
        }

        /// The length in seconds and the peak of what `source` plays
        fn played(source: SymphoniaSource) -> (f32, f32) {
            let (rate, channels) = (source.sample_rate().get(), source.channels().get());
            let samples: Vec<f32> = source.collect();
            let secs = samples.len() as f32 / (rate * channels as u32) as f32;
            (secs, samples.iter().fold(0.0, |peak, s| peak.max(s.abs())))
        }

        // --- with a decoder for AAC+: the system's libfdk-aac, or
        // AudioToolbox on macOS ---

        #[test]
        fn aac_and_aac_plus_play_whole_with_the_system_library() {
            if !he_aac_plays() {
                return;
            }
            for (object_type, bit_rate, stereo) in [
                (AudioObjectType::Mpeg4LowComplexity, 128_000, true),
                (AudioObjectType::Mpeg4HeAac, 64_000, true),
                (AudioObjectType::Mpeg4HeAac, 32_000, false),
                (AudioObjectType::Mpeg4HeAacV2, 32_000, true),
            ] {
                let stream = adts(object_type, bit_rate, 44_100, stereo);
                let source =
                    SymphoniaSource::new_with_hint(Cursor::new(stream), Some("aac")).unwrap();
                let slot = source.error_slot();
                let stats = source.decoder_stats();
                // The full band and both channels, whatever the profile
                assert_eq!(source.sample_rate().get(), 44_100, "{object_type:?}");
                // (FDK plays mono AAC+ on two channels: such a stream may
                // turn out to be HE-AAC v2, whose stereo is signalled late)
                let channels = source.channels().get();
                assert!(channels == 2 || !stereo, "{object_type:?}: {channels}");
                let (secs, peak) = played(source);
                assert!((1.4..1.7).contains(&secs), "{object_type:?}: {secs} s");
                assert!(peak > 0.2, "{object_type:?}: peak {peak}");
                assert_eq!(*slot.lock().unwrap(), None, "{object_type:?}");
                assert_eq!(stats.snapshot().1, 0, "{object_type:?}");
            }
        }

        #[test]
        fn the_system_library_rebuilds_the_top_of_the_band() {
            if !he_aac_plays() {
                return;
            }
            // The test audio has a 9 kHz tone: above the 5.5 kHz that the
            // 22.05 kHz core of HE-AAC at 44.1 kHz can carry, so only SBR
            // brings it back
            let stream = adts(AudioObjectType::Mpeg4HeAac, 64_000, 44_100, true);
            let whole = SymphoniaSource::new_with_hint(Cursor::new(stream.clone()), Some("aac"))
                .unwrap()
                .step_by(2)
                .collect::<Vec<f32>>();
            let core = open_built_in(stream);
            assert_eq!(core.sample_rate().get(), 22_050);
            let core = core.step_by(2).collect::<Vec<f32>>();
            assert!(tone(&whole, 44_100, 9000.0) > 0.01, "SBR's 9 kHz");
            // Both have the 220 Hz of the core
            assert!(tone(&whole, 44_100, 220.0) > 0.02);
            assert!(tone(&core, 22_050, 220.0) > 0.02);
        }

        /// How much of `samples` is a tone at `freq` (its amplitude)
        fn tone(samples: &[f32], rate: u32, freq: f32) -> f32 {
            // Past the decoder's start-up
            let samples = &samples[samples.len() / 4..];
            let step = 2.0 * std::f32::consts::PI * freq / rate as f32;
            let (sin, cos) =
                samples
                    .iter()
                    .enumerate()
                    .fold((0.0f64, 0.0f64), |(sin, cos), (i, s)| {
                        let phase = step * i as f32;
                        (
                            sin + (s * phase.sin()) as f64,
                            cos + (s * phase.cos()) as f64,
                        )
                    });
            (2.0 * (sin * sin + cos * cos).sqrt() / samples.len() as f64) as f32
        }

        // --- fMP4: HLS with an init segment (`#EXT-X-MAP`) ---

        /// The AudioSpecificConfig of an MP4 track for `stream` (ADTS):
        /// `object_type` 2 for AAC, or 5 (SBR) and 29 (PS) for AAC+, which
        /// then names the rate SBR puts out, twice that of the core
        fn config_of(stream: &[u8], object_type: u32) -> Vec<u8> {
            let rate_index = u32::from(stream[2] >> 2) & 0x0F;
            let channels = (u32::from(stream[2] & 0x01) << 2) | u32::from(stream[3] >> 6);
            if object_type == 2 {
                let config = (object_type << 11) | (rate_index << 7) | (channels << 3);
                return (config as u16).to_be_bytes().to_vec();
            }
            let config = (object_type << 27)
                | (rate_index << 23)
                | (channels << 19)
                | ((rate_index - 3) << 15)
                | (2 << 10);
            config.to_be_bytes().to_vec()
        }

        /// `stream` (ADTS, to play at `rate`) as an HLS station sends it in
        /// fMP4: an init segment whose `esds` has no SLConfigDescriptor,
        /// and media segments of `per_segment` frames, each with `extra`
        /// bytes of other boxes
        fn fmp4(
            stream: &[u8],
            object_type: u32,
            rate: u32,
            per_segment: usize,
            extra: usize,
        ) -> Vec<Vec<u8>> {
            use crate::stream::fmp4_fixture::{
                adts_frames, init_segment, media_segment, mp4_box, Track,
            };
            // A frame of AAC+ is 1024 samples of the core: 2048 played
            let frame_duration = if object_type == 2 { 1024 } else { 2048 };
            let track = Track::Aac {
                config: &config_of(stream, object_type),
                sl_config: false,
            };
            let mut parts = vec![init_segment(track, rate, 2, frame_duration)];
            let event = mp4_box(b"emsg", &vec![0; extra]);
            for (n, frames) in adts_frames(stream).chunks(per_segment).enumerate() {
                let start = (n * per_segment) as u64 * u64::from(frame_duration);
                parts.push(media_segment(n as u32 + 1, start, frames, &event));
            }
            parts
        }

        #[test]
        fn fmp4_aac_and_aac_plus_play_whole() {
            let he_aac_plays = he_aac_plays();
            for (encoded, object_type, bit_rate, name) in [
                (AudioObjectType::Mpeg4LowComplexity, 2, 128_000, "AAC"),
                (AudioObjectType::Mpeg4HeAac, 5, 64_000, "AAC+"),
                (AudioObjectType::Mpeg4HeAacV2, 29, 32_000, "AAC+"),
            ] {
                if object_type != 2 && !he_aac_plays {
                    continue;
                }
                let stream = adts(encoded, bit_rate, 44_100, true);
                let mut parts = fmp4(&stream, object_type, 44_100, 10, 24).into_iter();
                // As the HLS reader gets them: the init segment with the
                // first media segment, then one segment at a time
                let first = [parts.next().unwrap(), parts.next().unwrap()].concat();
                let (sender, receiver) = crossbeam_channel::unbounded();
                let (reader, _cancel) =
                    crate::stream::hls::HlsReader::from_test_channel(receiver, first);
                parts.for_each(|part| sender.send(part).unwrap());
                drop(sender);

                let source = SymphoniaSource::new_with_hint(reader, Some("mp4"))
                    .unwrap_or_else(|e| panic!("{encoded:?}: {e}"));
                let slot = source.error_slot();
                let stats = source.decoder_stats();
                assert_eq!(source.sample_rate().get(), 44_100, "{encoded:?}");
                assert_eq!(source.channels().get(), 2, "{encoded:?}");
                assert_eq!(source.codec_name(), name, "{encoded:?}");
                let (secs, peak) = played(source);
                assert!((1.4..1.7).contains(&secs), "{encoded:?}: {secs} s");
                assert!(peak > 0.2, "{encoded:?}: peak {peak}");
                assert_eq!(*slot.lock().unwrap(), None, "{encoded:?}");
                assert_eq!(stats.snapshot().1, 0, "{encoded:?}");
            }
        }

        /// What `stream` plays as, read by a new demuxer every `fragments`
        /// fragments: the samples, the rate they end at and the codec's
        /// name then
        fn played_restarting(stream: Vec<u8>, fragments: u32) -> (Vec<f32>, u32, String) {
            let mut source =
                start_open_restarting(Cursor::new(stream), Some("mp4".to_string()), fragments)
                    .unwrap()
                    .recv()
                    .unwrap()
                    .unwrap();
            let slot = source.error_slot();
            let stats = source.decoder_stats();
            let samples: Vec<f32> = source.by_ref().collect();
            assert_eq!(*slot.lock().unwrap(), None);
            assert_eq!(stats.snapshot().1, 0, "decode errors");
            (samples, source.sample_rate, source.codec_name().to_string())
        }

        #[test]
        fn a_new_demuxer_every_few_fragments_plays_the_same() {
            // An endless fMP4 stream is read by one demuxer after another
            // (`fmp4_restart`), and the decoder plays on: not a sample is
            // lost, repeated or changed
            let he_aac_plays = he_aac_plays();
            for (encoded, object_type, bit_rate) in [
                (AudioObjectType::Mpeg4LowComplexity, 2, 128_000),
                (AudioObjectType::Mpeg4HeAac, 5, 64_000),
                (AudioObjectType::Mpeg4HeAacV2, 29, 32_000),
            ] {
                if object_type != 2 && !he_aac_plays {
                    continue;
                }
                let stream = adts(encoded, bit_rate, 44_100, true);
                let parts = fmp4(&stream, object_type, 44_100, 3, 24);
                assert!(parts.len() > 8, "{} segments", parts.len());
                let (whole, rate, name) = played_restarting(parts.concat(), u32::MAX);
                assert!(
                    whole.len() > 100_000,
                    "{encoded:?}: {} samples",
                    whole.len()
                );
                for fragments in [1, 3] {
                    let (restarted, restarted_rate, restarted_name) =
                        played_restarting(parts.concat(), fragments);
                    assert_eq!(restarted.len(), whole.len(), "{encoded:?}, {fragments}");
                    assert!(
                        restarted == whole,
                        "{encoded:?}, {fragments}: other samples"
                    );
                    assert_eq!((restarted_rate, &restarted_name), (rate, &name));
                }
            }
        }

        #[test]
        fn a_new_init_segment_in_mid_stream_is_followed() {
            // The station changes its encoding: stereo at 44.1 kHz, then
            // mono at 32 kHz. The demuxer reads one init segment, so a new
            // one starts at the second, with a decoder for it.
            let first = adts(AudioObjectType::Mpeg4LowComplexity, 128_000, 44_100, true);
            let second = adts(AudioObjectType::Mpeg4LowComplexity, 64_000, 32_000, false);
            let stream = [
                fmp4(&first, 2, 44_100, 10, 0).concat(),
                fmp4(&second, 2, 32_000, 10, 0).concat(),
            ]
            .concat();
            let mut source = SymphoniaSource::new_with_hint(Cursor::new(stream), Some("mp4"))
                .expect("the stream opens");
            let slot = source.error_slot();
            let stats = source.decoder_stats();
            assert_eq!((source.sample_rate, source.channels), (44_100, 2));
            let mut secs = [0.0, 0.0];
            while source.next().is_some() {
                let part = usize::from(source.sample_rate == 32_000);
                assert_eq!(source.channels, [2, 1][part]);
                secs[part] += 1.0 / (source.sample_rate as f32 * f32::from(source.channels));
            }
            assert_eq!(*slot.lock().unwrap(), None);
            assert_eq!(stats.snapshot().1, 0, "decode errors");
            assert!((1.4..1.7).contains(&secs[0]), "first: {} s", secs[0]);
            assert!((1.4..1.7).contains(&secs[1]), "second: {} s", secs[1]);
            assert_eq!(source.codec_name(), "AAC");
        }

        #[test]
        fn an_fmp4_hls_station_plays_and_shows_its_bitrate() {
            use crate::stream::test_server::{Route, TestServer};

            // Segments of a second (47 frames of 1024 samples), each with
            // 16 000 bytes that are no audio: as much as the audio itself
            let stream = adts(AudioObjectType::Mpeg4LowComplexity, 128_000, 48_000, true);
            let frames = crate::stream::fmp4_fixture::adts_frames(&stream).len();
            let parts = fmp4(&stream, 2, 48_000, 47, 16_000);
            let server = TestServer::start();
            let mut playlist = "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:1\n\
                #EXT-X-MAP:URI=\"init.mp4\"\n"
                .to_string();
            server.route("/init.mp4", Route::new(parts[0].clone()));
            for (n, segment) in parts[1..].iter().enumerate() {
                let secs = (frames - n * 47).min(47) as f32 * 1024.0 / 48_000.0;
                playlist += &format!("#EXTINF:{secs:.6},\nseg{n}.m4s\n");
                server.route(&format!("/seg{n}.m4s"), Route::new(segment.clone()));
            }
            playlist += "#EXT-X-ENDLIST\n";
            server.route("/live.m3u8", Route::new(playlist));

            let resolved = crate::stream::StreamResolver::resolve(&server.url("/live.m3u8"))
                .expect("the station is found");
            // The audio alone, from the first segment on
            assert_eq!(resolved.info.bitrate, Some(128));
            let rates = resolved.hls_rates.clone().unwrap();
            let source = SymphoniaSource::new_with_hint(resolved.reader, Some("mp4")).unwrap();
            let slot = source.error_slot();
            assert_eq!(source.codec_name(), "AAC");
            assert_eq!(source.sample_rate().get(), 48_000);
            let (secs, peak) = played(source);
            assert!((1.4..1.7).contains(&secs), "{secs} s");
            assert!(peak > 0.2, "peak {peak}");
            assert_eq!(*slot.lock().unwrap(), None);
            // What came over the network is about twice the audio
            let (audio, network) = (rates.audio_kbps().unwrap(), rates.network_kbps().unwrap());
            assert!((120.0..136.0).contains(&audio), "audio {audio}");
            assert!(network > audio * 1.8, "network {network}, audio {audio}");
        }

        // --- macOS: AudioToolbox ---

        /// The test audio encoded by Apple's own encoder, as ADTS:
        /// `afconvert`, which every Mac has. `format` is "aach" (HE-AAC)
        /// or "aacp" (HE-AAC v2).
        #[cfg(target_os = "macos")]
        fn afconvert(format: &str, bit_rate: u32) -> Option<Vec<u8>> {
            let dir = std::env::temp_dir()
                .join(format!("radiotrope-test-{}-{format}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let (wav, aac) = (dir.join("in.wav"), dir.join("out.aac"));
            std::fs::write(&wav, make_wav(44_100, 2, &music(44_100, 1.5))).unwrap();
            let done = std::process::Command::new("afconvert")
                .args(["-f", "adts", "-d", format, "-b", &bit_rate.to_string()])
                .arg(&wav)
                .arg(&aac)
                .output();
            let stream = match done {
                Ok(output) if output.status.success() => std::fs::read(&aac).ok(),
                Ok(output) => {
                    eprintln!("afconvert: {}", String::from_utf8_lossy(&output.stderr));
                    None
                }
                Err(error) => {
                    eprintln!("afconvert: {error}");
                    None
                }
            };
            let _ = std::fs::remove_dir_all(&dir);
            if stream.is_none() {
                eprintln!("skipped: afconvert did not encode {format}");
            }
            stream
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn aac_plus_from_apples_encoder_plays_whole() {
            // Another encoder than FDK's, and one that opens the stream
            // with a silent frame that says nothing about SBR
            for (format, bit_rate) in [("aach", 64_000), ("aacp", 32_000)] {
                let Some(stream) = afconvert(format, bit_rate) else {
                    continue;
                };
                let source =
                    SymphoniaSource::new_with_hint(Cursor::new(stream), Some("aac")).unwrap();
                let slot = source.error_slot();
                let stats = source.decoder_stats();
                assert_eq!(source.codec_name(), "AAC+", "{format}");
                assert_eq!(
                    (source.sample_rate().get(), source.channels().get()),
                    (44_100, 2),
                    "{format}"
                );
                let samples: Vec<f32> = source.collect();
                let secs = samples.len() as f32 / 2.0 / 44_100.0;
                assert!((1.4..1.8).contains(&secs), "{format}: {secs} s");
                let (left, right): (Vec<f32>, Vec<f32>) = samples
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&[l, r]| (l, r))
                    .unzip();
                // The tones of the test audio, not silence or noise: 220 Hz
                // on both sides, 330 Hz on the left and 660 Hz on the right
                assert!(tone(&left, 44_100, 220.0) > 0.05, "{format}: 220 Hz");
                assert!(tone(&right, 44_100, 220.0) > 0.05, "{format}: 220 Hz");
                assert!(tone(&left, 44_100, 330.0) > 0.05, "{format}: 330 Hz");
                assert!(tone(&right, 44_100, 660.0) > 0.05, "{format}: 660 Hz");
                // Nothing where the test audio has nothing
                assert!(tone(&left, 44_100, 3000.0) < 0.01, "{format}: 3 kHz");
                let peak = samples.iter().fold(0.0f32, |peak, s| peak.max(s.abs()));
                assert!((0.2..1.0).contains(&peak), "{format}: peak {peak}");
                assert_eq!(*slot.lock().unwrap(), None, "{format}");
                assert_eq!(stats.snapshot().1, 0, "{format}");
            }
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn audio_toolbox_plays_the_tones_of_each_profile() {
            if aac::active() != aac::AacDecoderKind::AudioToolbox {
                eprintln!("skipped: AudioToolbox is not the decoder in use");
                return;
            }
            // A mono core with SBR plays on two channels, as with FDK: it
            // could be HE-AAC v2
            plays_the_tones_of_each_profile(2);
        }

        #[cfg(windows)]
        #[test]
        fn media_foundation_plays_the_tones_of_each_profile() {
            if aac::active() != aac::AacDecoderKind::MediaFoundation {
                eprintln!("skipped: Media Foundation is not the decoder in use");
                return;
            }
            plays_the_tones_of_each_profile(MF_MONO_AAC_PLUS_CHANNELS);
        }

        /// The channels Media Foundation plays a mono core with SBR on
        #[cfg(windows)]
        const MF_MONO_AAC_PLUS_CHANNELS: u16 = 2;

        /// The system's own decoder (AudioToolbox, Media Foundation) plays
        /// the tones of the test audio in each profile. A mono core with
        /// SBR plays on `mono_plus` channels.
        #[cfg(any(target_os = "macos", windows))]
        fn plays_the_tones_of_each_profile(mono_plus: u16) {
            // (profile, bit rate, stereo in, channels out, stereo out)
            for (object_type, bit_rate, stereo, channels, wide) in [
                (AudioObjectType::Mpeg4LowComplexity, 128_000, true, 2, true),
                (AudioObjectType::Mpeg4HeAac, 64_000, true, 2, true),
                (AudioObjectType::Mpeg4HeAac, 32_000, false, mono_plus, false),
                (AudioObjectType::Mpeg4HeAacV2, 32_000, true, 2, true),
            ] {
                let stream = adts(object_type, bit_rate, 44_100, stereo);
                let source =
                    SymphoniaSource::new_with_hint(Cursor::new(stream), Some("aac")).unwrap();
                assert_eq!(
                    (source.sample_rate().get(), source.channels().get()),
                    (44_100, channels),
                    "{object_type:?}"
                );
                let samples: Vec<f32> = source.collect();
                let (left, right): (Vec<f32>, Vec<f32>) = if channels == 1 {
                    (samples.clone(), samples)
                } else {
                    samples
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|&[l, r]| (l, r))
                        .unzip()
                };
                for side in [&left, &right] {
                    assert!(tone(side, 44_100, 220.0) > 0.05, "{object_type:?}");
                    assert!(tone(side, 44_100, 1760.0) > 0.05, "{object_type:?}");
                    assert!(tone(side, 44_100, 3000.0) < 0.01, "{object_type:?}");
                }
                // Parametric Stereo brings the two sides back: 660 Hz is
                // on the right only
                let apart = left
                    .iter()
                    .zip(&right)
                    .fold(0.0f32, |most, (l, r)| most.max((l - r).abs()));
                assert_eq!(apart > 0.05, wide, "{object_type:?}: {apart}");
            }
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn audio_toolbox_follows_a_stream_that_turns_into_aac_plus() {
            if aac::active() != aac::AacDecoderKind::AudioToolbox {
                eprintln!("skipped: AudioToolbox is not the decoder in use");
                return;
            }
            follows_a_stream_that_turns_into_aac_plus();
        }

        #[cfg(windows)]
        #[test]
        fn media_foundation_follows_a_stream_that_turns_into_aac_plus() {
            if aac::active() != aac::AacDecoderKind::MediaFoundation {
                eprintln!("skipped: Media Foundation is not the decoder in use");
                return;
            }
            follows_a_stream_that_turns_into_aac_plus();
        }

        #[cfg(any(target_os = "macos", windows))]
        fn follows_a_stream_that_turns_into_aac_plus() {
            // Both declare 22.05 kHz stereo in their headers: plain AAC
            // for a while, then HE-AAC that plays at 44.1 kHz (an HLS
            // stream can do that on one track)
            let plain = adts(AudioObjectType::Mpeg4LowComplexity, 64_000, 22_050, true);
            let plus = adts(AudioObjectType::Mpeg4HeAac, 64_000, 44_100, true);
            let stream = [plain.repeat(3), plus.repeat(12)].concat();
            let mut source =
                SymphoniaSource::new_with_hint(Cursor::new(stream), Some("aac")).unwrap();
            assert_eq!(source.codec_name(), "AAC");
            assert_eq!(source.sample_rate().get(), 22_050);
            let slot = source.error_slot();
            for _ in source.by_ref() {}
            assert_eq!(*slot.lock().unwrap(), None);
            assert_eq!(source.codec_name(), "AAC+");
            assert_eq!(source.sample_rate().get(), 44_100);
        }

        #[cfg(all(target_os = "macos", feature = "system-fdk"))]
        #[test]
        fn audio_toolbox_and_fdk_play_the_same() {
            use aac::AacDecoderKind::{AudioToolbox, FdkSystem};
            if !FdkSystem.available() {
                eprintln!("skipped: no libfdk-aac to compare AudioToolbox with");
                return;
            }
            for (object_type, bit_rate, stereo) in [
                (AudioObjectType::Mpeg4LowComplexity, 128_000, true),
                (AudioObjectType::Mpeg4HeAac, 64_000, true),
                (AudioObjectType::Mpeg4HeAac, 32_000, false),
                (AudioObjectType::Mpeg4HeAacV2, 32_000, true),
            ] {
                let stream = adts(object_type, bit_rate, 44_100, stereo);
                let play = |kind| {
                    let source = open_with(kind, stream.clone());
                    let format = (source.sample_rate().get(), source.channels().get());
                    let name = source.codec_name().to_string();
                    (format, name, source.collect::<Vec<f32>>())
                };
                let (apple_format, apple_name, apple) = play(AudioToolbox);
                let (fdk_format, fdk_name, fdk) = play(FdkSystem);
                assert_eq!(apple_format, fdk_format, "{object_type:?}");
                assert_eq!(apple_name, fdk_name, "{object_type:?}");
                // Two decoders never round alike: the same samples would
                // be one decoder played twice
                assert!(apple != fdk, "{object_type:?}: one decoder played both");
                let step = apple_format.1 as usize;
                let left = |samples: &[f32]| -> Vec<f32> {
                    samples.iter().step_by(step).copied().collect()
                };
                for freq in [220.0, 1760.0, 5000.0] {
                    let (a, f) = (
                        tone(&left(&apple), 44_100, freq),
                        tone(&left(&fdk), 44_100, freq),
                    );
                    assert!(
                        (a - f).abs() < 0.02,
                        "{object_type:?}: {freq} Hz is {a} with AudioToolbox, {f} with FDK"
                    );
                }
                let secs = |samples: &[f32]| samples.len() as f32 / step as f32 / 44_100.0;
                assert!(
                    (secs(&apple) - secs(&fdk)).abs() < 0.1,
                    "{object_type:?}: {} s and {} s",
                    secs(&apple),
                    secs(&fdk)
                );
            }
        }

        /// The least signal-to-noise ratio of plain AAC from two decoders,
        /// lined up: both follow the same standard, so what is left is
        /// rounding. Against libfdk-aac that is the rounding of its 16-bit
        /// samples, about 84 dB under this test audio at every rate, the
        /// same for Media Foundation and the built-in decoder. 60 dB
        /// leaves room for another build of either, and still hears a
        /// click a frame at a thirtieth of the audio's level.
        ///
        /// (libfdk-aac's audio comes a frame and its limiter's 15 ms later
        /// than the others': the lags printed, 1685 samples at 44.1 kHz.)
        #[cfg(any(windows, feature = "system-fdk"))]
        const SAME_AAC_SNR_DB: f32 = 60.0;

        /// The first channel of plain AAC (a test stream) played by `kind`
        #[cfg(any(windows, feature = "system-fdk"))]
        fn plain_aac_with(
            kind: aac::AacDecoderKind,
            bit_rate: u32,
            rate: u32,
            stereo: bool,
        ) -> Vec<f32> {
            let stream = adts(AudioObjectType::Mpeg4LowComplexity, bit_rate, rate, stereo);
            let source = open_with(kind, stream);
            let channels = source.channels().get();
            first_channel(&source.collect::<Vec<f32>>(), channels)
        }

        /// Media Foundation and libfdk-aac (a DLL next to the test, in the
        /// Windows job's "libfdk-aac, compared" step) give the same audio.
        /// That step fails if this test did not run.
        #[cfg(all(windows, feature = "system-fdk"))]
        #[test]
        fn media_foundation_and_fdk_play_the_same() {
            use aac::AacDecoderKind::{FdkSystem, MediaFoundation};
            if !MediaFoundation.available() {
                eprintln!("skipped: Media Foundation is not on this system");
                return;
            }
            if !FdkSystem.available() {
                eprintln!("skipped: no libfdk-aac to compare Media Foundation with");
                return;
            }
            for (object_type, bit_rate, rate, stereo) in [
                (AudioObjectType::Mpeg4LowComplexity, 128_000, 44_100, true),
                (AudioObjectType::Mpeg4LowComplexity, 128_000, 48_000, true),
                (AudioObjectType::Mpeg4LowComplexity, 64_000, 22_050, true),
                (AudioObjectType::Mpeg4LowComplexity, 64_000, 32_000, false),
                (AudioObjectType::Mpeg4LowComplexity, 16_000, 8_000, false),
                (AudioObjectType::Mpeg4HeAac, 64_000, 44_100, true),
                (AudioObjectType::Mpeg4HeAac, 32_000, 44_100, false),
                (AudioObjectType::Mpeg4HeAac, 48_000, 48_000, true),
                (AudioObjectType::Mpeg4HeAac, 32_000, 32_000, true),
                (AudioObjectType::Mpeg4HeAacV2, 32_000, 44_100, true),
            ] {
                let name = fixture_name(object_type, bit_rate, rate, stereo);
                let stream = adts(object_type, bit_rate, rate, stereo);
                let play = |kind| {
                    let source = open_with(kind, stream.clone());
                    let format = (source.sample_rate().get(), source.channels().get());
                    let label = source.codec_name().to_string();
                    let slot = source.error_slot();
                    let stats = source.decoder_stats();
                    let samples = source.collect::<Vec<f32>>();
                    assert_eq!(*slot.lock().unwrap(), None, "{name} with {kind}");
                    assert_eq!(stats.snapshot().1, 0, "{name} with {kind}");
                    (format, label, samples)
                };
                let (mf_format, mf_label, mf) = play(MediaFoundation);
                let (fdk_format, fdk_label, fdk) = play(FdkSystem);
                assert_eq!(mf_format, fdk_format, "{name}");
                assert_eq!(mf_label, fdk_label, "{name}");
                // Two decoders never round alike: the same samples would
                // be libfdk-aac played twice (Media Foundation turning
                // the stream down, or the choice not reaching the decoder)
                assert!(mf != fdk, "{name}: one decoder played both");
                let (out_rate, channels) = mf_format;
                let (mf, fdk) = (first_channel(&mf, channels), first_channel(&fdk, channels));
                for freq in [220.0, 1760.0, 5000.0] {
                    if freq * 2.5 > out_rate as f32 {
                        continue;
                    }
                    let (m, f) = (tone(&mf, out_rate, freq), tone(&fdk, out_rate, freq));
                    assert!(
                        (m - f).abs() < 0.02,
                        "{name}: {freq} Hz is {m} with Media Foundation, {f} with FDK"
                    );
                }
                // The same length, less the last frame, which Media
                // Foundation holds back and is never asked for (PROBE R6):
                // 128 ms at 8 kHz
                let frame = if object_type == AudioObjectType::Mpeg4LowComplexity {
                    1024
                } else {
                    2048
                };
                let short = fdk.len().checked_sub(mf.len());
                assert!(
                    short.is_some_and(|short| short <= frame),
                    "{name}: {} frames with Media Foundation, {} with FDK",
                    mf.len(),
                    fdk.len()
                );
                // Plain AAC: the same samples, give or take rounding
                if object_type == AudioObjectType::Mpeg4LowComplexity {
                    let (lag, snr) = aligned_snr(&fdk, &mf);
                    eprintln!("compared: {name}: lag {lag}, {snr:.1} dB");
                    assert!(snr > SAME_AAC_SNR_DB, "{name}: {snr:.1} dB at lag {lag}");
                }
            }
            eprintln!("tested: Media Foundation and FDK play the same");
        }

        /// The built-in decoder and libfdk-aac give the same plain AAC: the
        /// check `media_foundation_and_fdk_play_the_same` makes, on every
        /// system with libfdk-aac
        #[cfg(feature = "system-fdk")]
        #[test]
        fn the_built_in_decoder_and_fdk_play_plain_aac_the_same() {
            use aac::AacDecoderKind::{BuiltIn, FdkSystem};
            if !FdkSystem.available() {
                eprintln!("skipped: no libfdk-aac with HE-AAC on this system");
                return;
            }
            for (bit_rate, rate, stereo) in [
                (128_000, 44_100, true),
                (64_000, 32_000, false),
                (64_000, 22_050, true),
                (16_000, 8_000, false),
            ] {
                let (lag, snr) = aligned_snr(
                    &plain_aac_with(FdkSystem, bit_rate, rate, stereo),
                    &plain_aac_with(BuiltIn, bit_rate, rate, stereo),
                );
                eprintln!("compared: {rate} Hz with the built-in decoder: lag {lag}, {snr:.1} dB");
                assert!(snr > SAME_AAC_SNR_DB, "{rate} Hz: {snr:.1} dB at lag {lag}");
            }
            // And the check sees a difference: the left side is not the
            // right one (a 330 Hz tone on one, 660 Hz on the other)
            let stereo = adts(AudioObjectType::Mpeg4LowComplexity, 128_000, 44_100, true);
            let both = open_with(FdkSystem, stereo).collect::<Vec<f32>>();
            let (left, right) = (first_channel(&both, 2), first_channel(&both[1..], 2));
            assert!(aligned_snr(&left, &right).1 < 10.0);
        }

        /// Media Foundation and the built-in decoder give the same plain
        /// AAC, sample for sample: no lag, and nothing but rounding between
        /// them. Unlike the comparison with libfdk-aac this needs no DLL,
        /// so it runs in every Windows job, ARM64 too.
        #[cfg(windows)]
        #[test]
        fn media_foundation_and_the_built_in_decoder_play_plain_aac_the_same() {
            use aac::AacDecoderKind::{BuiltIn, MediaFoundation};
            if !MediaFoundation.available() {
                eprintln!("skipped: Media Foundation is not on this system");
                return;
            }
            for (bit_rate, rate, stereo) in [
                (128_000, 44_100, true),
                (128_000, 48_000, true),
                (64_000, 32_000, false),
                (64_000, 22_050, true),
                (32_000, 16_000, false),
                (16_000, 8_000, false),
            ] {
                let built_in = plain_aac_with(BuiltIn, bit_rate, rate, stereo);
                let mf = plain_aac_with(MediaFoundation, bit_rate, rate, stereo);
                assert!(mf != built_in, "{rate} Hz: one decoder played both");
                let (lag, snr) = aligned_snr(&built_in, &mf);
                eprintln!("compared: {rate} Hz, Media Foundation with the built-in decoder: lag {lag}, {snr:.1} dB");
                assert_eq!(lag, 0, "{rate} Hz: {snr:.1} dB");
                assert!(snr > SAME_AAC_SNR_DB, "{rate} Hz: {snr:.1} dB");
            }
        }

        /// The rates Media Foundation plays (8 to 48 kHz out), and the ones
        /// it turns down at open (above 48 kHz), which libfdk-aac or the
        /// built-in decoder play instead, with no error
        #[cfg(windows)]
        #[test]
        fn rates_media_foundation_plays_and_the_ones_it_leaves_to_the_others() {
            use aac::AacDecoderKind::{FdkSystem, MediaFoundation};
            if !MediaFoundation.available() {
                eprintln!("skipped: Media Foundation is not on this system");
                return;
            }
            // (profile, bit rate, rate, stereo in, channels out, label,
            // played by Media Foundation)
            for (object_type, bit_rate, rate, stereo, channels, label, by_mf) in [
                (
                    AudioObjectType::Mpeg4LowComplexity,
                    16_000,
                    8_000,
                    false,
                    1,
                    "AAC",
                    true,
                ),
                (
                    AudioObjectType::Mpeg4LowComplexity,
                    32_000,
                    16_000,
                    false,
                    1,
                    "AAC",
                    true,
                ),
                (
                    AudioObjectType::Mpeg4LowComplexity,
                    64_000,
                    22_050,
                    true,
                    2,
                    "AAC",
                    true,
                ),
                (
                    AudioObjectType::Mpeg4LowComplexity,
                    32_000,
                    22_050,
                    false,
                    1,
                    "AAC",
                    true,
                ),
                (
                    AudioObjectType::Mpeg4LowComplexity,
                    64_000,
                    32_000,
                    false,
                    1,
                    "AAC",
                    true,
                ),
                (
                    AudioObjectType::Mpeg4LowComplexity,
                    128_000,
                    44_100,
                    true,
                    2,
                    "AAC",
                    true,
                ),
                (
                    AudioObjectType::Mpeg4LowComplexity,
                    128_000,
                    48_000,
                    true,
                    2,
                    "AAC",
                    true,
                ),
                (
                    AudioObjectType::Mpeg4HeAac,
                    32_000,
                    32_000,
                    true,
                    2,
                    "AAC+",
                    true,
                ),
                (
                    AudioObjectType::Mpeg4HeAac,
                    64_000,
                    44_100,
                    true,
                    2,
                    "AAC+",
                    true,
                ),
                (
                    AudioObjectType::Mpeg4HeAac,
                    48_000,
                    48_000,
                    true,
                    2,
                    "AAC+",
                    true,
                ),
                // Above 48 kHz: turned down at open
                (
                    AudioObjectType::Mpeg4LowComplexity,
                    128_000,
                    96_000,
                    true,
                    2,
                    "AAC",
                    false,
                ),
            ] {
                let name = fixture_name(object_type, bit_rate, rate, stereo);
                let source = open_with(MediaFoundation, adts(object_type, bit_rate, rate, stereo));
                // Who plays it. Media Foundation and libfdk-aac both decode
                // SBR, so they are told apart only where there is no
                // libfdk-aac (the "Media Foundation" step in CI): a stream
                // left to the others is then the built-in decoder's.
                if !FdkSystem.available() {
                    assert_eq!(
                        aac::decodes_sbr(source.decoder.as_ref()),
                        by_mf,
                        "{name}: played by Media Foundation"
                    );
                }
                assert_eq!(
                    (source.sample_rate().get(), source.channels().get()),
                    (rate, channels),
                    "{name}"
                );
                assert_eq!(source.codec_name(), label, "{name}");
                let slot = source.error_slot();
                let stats = source.decoder_stats();
                let samples = source.collect::<Vec<f32>>();
                assert_eq!(*slot.lock().unwrap(), None, "{name}");
                assert_eq!(stats.snapshot().1, 0, "{name}");
                // Whole, less the last frame or two the decoder holds back
                let secs = samples.len() as f32 / (rate * u32::from(channels)) as f32;
                assert!((1.2..1.7).contains(&secs), "{name}: {secs} s");
                let left = first_channel(&samples, channels);
                assert!(tone(&left, rate, 220.0) > 0.05, "{name}: 220 Hz");
            }
        }

        /// HE-AAC v1 with a mono core plays on two channels, the same on
        /// both (PROBE R5, as libfdk-aac and AudioToolbox do), from ADTS
        /// and from fMP4 that names SBR. Plain AAC in mono stays mono.
        #[cfg(windows)]
        #[test]
        fn mono_aac_plus_with_media_foundation() {
            use aac::AacDecoderKind::MediaFoundation;
            if !MediaFoundation.available() {
                eprintln!("skipped: Media Foundation is not on this system");
                return;
            }
            let stream = adts(AudioObjectType::Mpeg4HeAac, 32_000, 44_100, false);
            let check = |source: SymphoniaSource, from: &str| {
                assert_eq!(source.codec_name(), "AAC+", "{from}");
                assert_eq!(
                    (source.sample_rate().get(), source.channels().get()),
                    (44_100, MF_MONO_AAC_PLUS_CHANNELS),
                    "{from}"
                );
                let slot = source.error_slot();
                let samples = source.collect::<Vec<f32>>();
                assert_eq!(*slot.lock().unwrap(), None, "{from}");
                let (left, right) = (first_channel(&samples, 2), first_channel(&samples[1..], 2));
                let apart = left
                    .iter()
                    .zip(&right)
                    .fold(0.0f32, |most, (l, r)| most.max((l - r).abs()));
                assert!(apart < 0.01, "{from}: the sides differ by {apart}");
                let secs = left.len() as f32 / 44_100.0;
                assert!((1.4..1.7).contains(&secs), "{from}: {secs} s");
                assert!(tone(&left, 44_100, 220.0) > 0.05, "{from}: 220 Hz");
            };
            check(open_with(MediaFoundation, stream.clone()), "ADTS");
            let fmp4 = fmp4(&stream, 5, 44_100, 10, 0).concat();
            check(open_with_hint(MediaFoundation, fmp4, "mp4"), "fMP4");
            // Plain AAC in mono: one channel
            for (bit_rate, rate) in [(32_000, 22_050), (64_000, 32_000)] {
                let mono = adts(AudioObjectType::Mpeg4LowComplexity, bit_rate, rate, false);
                let source = open_with(MediaFoundation, mono);
                assert_eq!(source.codec_name(), "AAC");
                assert_eq!(
                    (source.sample_rate().get(), source.channels().get()),
                    (rate, 1)
                );
            }
        }

        // --- without it: the built-in decoder ---

        #[test]
        fn without_the_library_plain_aac_plays_the_same() {
            let source = open_built_in(adts(
                AudioObjectType::Mpeg4LowComplexity,
                128_000,
                44_100,
                true,
            ));
            assert_eq!(source.codec_name(), "AAC");
            assert_eq!(
                (source.sample_rate().get(), source.channels().get()),
                (44_100, 2)
            );
            let slot = source.error_slot();
            let (secs, peak) = played(source);
            assert!((1.4..1.7).contains(&secs), "{secs} s");
            assert!(peak > 0.2, "peak {peak}");
            assert_eq!(*slot.lock().unwrap(), None);
        }

        #[test]
        fn without_the_library_aac_plus_plays_its_core() {
            // Half the band, and HE-AAC v2 in mono: plain AAC is what plays
            for (object_type, bit_rate, channels) in [
                (AudioObjectType::Mpeg4HeAac, 64_000, 2),
                (AudioObjectType::Mpeg4HeAacV2, 32_000, 1),
            ] {
                let source = open_built_in(adts(object_type, bit_rate, 44_100, true));
                assert_eq!(source.codec_name(), "AAC", "{object_type:?}");
                assert_eq!(
                    (source.sample_rate().get(), source.channels().get()),
                    (22_050, channels),
                    "{object_type:?}"
                );
                let slot = source.error_slot();
                let stats = source.decoder_stats();
                let (secs, peak) = played(source);
                assert!((1.4..1.7).contains(&secs), "{object_type:?}: {secs} s");
                assert!(peak > 0.2, "{object_type:?}: peak {peak}");
                assert_eq!(*slot.lock().unwrap(), None, "{object_type:?}");
                assert_eq!(stats.snapshot().1, 0, "{object_type:?}");
            }
        }

        #[test]
        fn without_the_library_a_new_track_stays_with_the_built_in_decoder() {
            let stream = adts(AudioObjectType::Mpeg4HeAac, 64_000, 44_100, true);
            let mut source = open_built_in(stream);
            aac::with_built_in_only(|| source.reset_track()).unwrap();
            assert!(source.decode_next_packet());
            assert_eq!(source.codec_name(), "AAC");
            assert_eq!(source.sample_rate().get(), 22_050);
        }

        #[test]
        fn without_the_library_a_track_that_declares_he_aac_is_plain_aac() {
            // MP4 naming SBR outright: only the core plays, at its own rate
            let track = mp4_track(Some(44_100), Some(config(5, 7)));
            assert!(!is_aac_plus(&track, 22_050, false));
        }

        #[test]
        fn a_reconnect_into_the_middle_of_a_frame_keeps_playing() {
            let stream = adts(AudioObjectType::Mpeg4LowComplexity, 128_000, 44_100, true);
            let whole = SymphoniaSource::new_with_hint(Cursor::new(stream.clone()), Some("aac"))
                .unwrap()
                .count();
            // The connection dropped, and the reconnect lands in the middle
            // of a frame, on bytes that look like an ADTS header for two AAC
            // frames (which the demuxer doesn't read)
            let cut = from_frame(&stream, 10).len();
            let mut spliced = stream[..stream.len() - cut].to_vec();
            spliced.extend_from_slice(&[0xFF, 0xF1, 0x50, 0x80, 0x10, 0x00, 0x01, 0x23, 0x45]);
            spliced.extend_from_slice(&from_frame(&stream, 20));

            let source = SymphoniaSource::new_with_hint(Cursor::new(spliced), Some("aac")).unwrap();
            let slot = source.error_slot();
            let played = source.count();
            assert_eq!(*slot.lock().unwrap(), None, "the stream ended on an error");
            assert!(played > whole / 2, "played {played} of {whole}");
        }

        #[test]
        fn plain_aac_is_called_aac() {
            let info = open(adts(
                AudioObjectType::Mpeg4LowComplexity,
                128_000,
                44_100,
                true,
            ));
            assert_eq!(info.codec_name, "AAC");
            assert_eq!((info.sample_rate, info.channels), (44_100, 2));
        }

        #[test]
        fn plain_aac_at_a_low_rate_is_still_aac() {
            // A low rate alone doesn't make AAC+: the decoder must double it
            let info = open(adts(
                AudioObjectType::Mpeg4LowComplexity,
                32_000,
                22_050,
                false,
            ));
            assert_eq!(info.codec_name, "AAC");
            assert_eq!((info.sample_rate, info.channels), (22_050, 1));
        }

        #[test]
        fn plain_aac_at_22_khz_stays_plain_aac() {
            // A decoder that put plain AAC out at twice its rate (as some
            // do for low rates) would make it look like AAC+
            let source = SymphoniaSource::new_with_hint(
                Cursor::new(adts(
                    AudioObjectType::Mpeg4LowComplexity,
                    64_000,
                    22_050,
                    true,
                )),
                Some("aac"),
            )
            .unwrap();
            assert_eq!(source.codec_name(), "AAC");
            assert_eq!(
                (source.sample_rate().get(), source.channels().get()),
                (22_050, 2)
            );
            let slot = source.error_slot();
            let (secs, peak) = played(source);
            assert!((1.4..1.7).contains(&secs), "{secs} s");
            assert!(peak > 0.2, "peak {peak}");
            assert_eq!(*slot.lock().unwrap(), None);
        }

        #[cfg(windows)]
        #[test]
        fn a_stream_media_foundation_turns_down_is_not_called_aac_plus() {
            use aac::AacDecoderKind::{FdkSystem, MediaFoundation};
            if aac::active() != MediaFoundation {
                eprintln!("skipped: Media Foundation is not the decoder in use");
                return;
            }
            // fMP4 that names SBR over a 48 kHz core: 96 kHz out, more than
            // Windows' decoder plays. It goes to the next decoder.
            let stream = adts(AudioObjectType::Mpeg4HeAac, 64_000, 96_000, true);
            let parts = fmp4(&stream, 5, 96_000, 10, 0);
            let source =
                SymphoniaSource::new_with_hint(Cursor::new(parts.concat()), Some("mp4")).unwrap();
            if FdkSystem.available() {
                // libfdk-aac plays it in full: that is AAC+
                assert_eq!(source.codec_name(), "AAC+");
                return;
            }
            // The built-in decoder plays its core: plain AAC, at 48 kHz
            assert_eq!(source.codec_name(), "AAC");
            assert_eq!(source.sample_rate().get(), 48_000);
            let slot = source.error_slot();
            let (secs, _) = played(source);
            assert!((1.4..1.7).contains(&secs), "{secs} s");
            assert_eq!(*slot.lock().unwrap(), None);
        }

        #[test]
        fn he_aac_is_called_aac_plus() {
            if !he_aac_plays() {
                return;
            }
            let info = open(adts(AudioObjectType::Mpeg4HeAac, 64_000, 44_100, true));
            assert_eq!(info.codec_name, "AAC+");
            assert_eq!((info.sample_rate, info.channels), (44_100, 2));
        }

        #[test]
        fn he_aac_at_48_khz_is_called_aac_plus() {
            if !he_aac_plays() {
                return;
            }
            let info = open(adts(AudioObjectType::Mpeg4HeAac, 48_000, 48_000, true));
            assert_eq!(info.codec_name, "AAC+");
            assert_eq!(info.sample_rate, 48_000);
        }

        #[test]
        fn mono_he_aac_is_called_aac_plus() {
            if !he_aac_plays() {
                return;
            }
            let info = open(adts(AudioObjectType::Mpeg4HeAac, 32_000, 44_100, false));
            assert_eq!(info.codec_name, "AAC+");
        }

        #[test]
        fn he_aac_v2_is_called_aac_plus() {
            if !he_aac_plays() {
                return;
            }
            let info = open(adts(AudioObjectType::Mpeg4HeAacV2, 32_000, 44_100, true));
            assert_eq!(info.codec_name, "AAC+");
            assert_eq!((info.sample_rate, info.channels), (44_100, 2));
        }

        #[test]
        fn tuning_in_mid_stream_still_finds_aac_plus() {
            if !he_aac_plays() {
                return;
            }
            let v1 = adts(AudioObjectType::Mpeg4HeAac, 64_000, 44_100, true);
            let v2 = adts(AudioObjectType::Mpeg4HeAacV2, 32_000, 44_100, true);
            for n in [1, 7, 20] {
                assert_eq!(
                    open(from_frame(&v1, n)).codec_name,
                    "AAC+",
                    "HE-AAC from frame {n}"
                );
                assert_eq!(
                    open(from_frame(&v2, n)).codec_name,
                    "AAC+",
                    "HE-AAC v2 from frame {n}"
                );
            }
        }

        #[test]
        fn tuning_in_mid_frame_still_tells_them_apart() {
            // A station's first bytes can land anywhere in a frame
            let plain = from_frame(
                &adts(AudioObjectType::Mpeg4LowComplexity, 128_000, 44_100, true),
                7,
            );
            let plus = from_frame(&adts(AudioObjectType::Mpeg4HeAac, 64_000, 44_100, true), 7);
            let he_aac_plays = he_aac_plays();
            for cut in [1, 100, 250] {
                assert_eq!(
                    open(plain[cut..].to_vec()).codec_name,
                    "AAC",
                    "AAC cut at {cut}"
                );
                if he_aac_plays {
                    assert_eq!(
                        open(plus[cut..].to_vec()).codec_name,
                        "AAC+",
                        "AAC+ cut at {cut}"
                    );
                }
            }
        }

        /// An MP4 track's AudioSpecificConfig: object type, rate index and
        /// stereo, as MP4 and fMP4 (HLS) carry it
        fn config(object_type: u16, rate_index: u16) -> Box<[u8]> {
            Box::new(((object_type << 11) | (rate_index << 7) | (2 << 3)).to_be_bytes())
        }

        fn mp4_track(
            sample_rate: Option<u32>,
            extra_data: Option<Box<[u8]>>,
        ) -> AudioCodecParameters {
            let mut params = AudioCodecParameters::new();
            params.for_codec(CODEC_ID_AAC);
            if let Some(rate) = sample_rate {
                params.with_sample_rate(rate);
            }
            if let Some(config) = extra_data {
                params.with_extra_data(config);
            }
            params
        }

        #[test]
        fn an_mp4_config_that_names_sbr_is_aac_plus() {
            // Explicit signalling: HE-AAC (5) or HE-AAC v2 (29), whatever the
            // rates say. The sample entry often gives the output rate.
            for object_type in [5, 29] {
                let track = mp4_track(Some(44_100), Some(config(object_type, 7)));
                assert!(
                    is_aac_plus(&track, 44_100, true),
                    "object type {object_type}"
                );
                assert!(
                    is_aac_plus(&track, 44_100, false),
                    "object type {object_type}"
                );
                // A decoder with SBR at a single rate keeps the rate
                assert!(
                    is_aac_plus(&track, 22_050, true),
                    "object type {object_type}"
                );
            }
        }

        #[test]
        fn an_mp4_config_gives_the_core_rate() {
            // Implicit signalling: the config has AAC-LC at the core rate,
            // while the sample entry may already say 44100
            let he_aac = mp4_track(Some(44_100), Some(config(2, 7)));
            assert!(is_aac_plus(&he_aac, 44_100, true));
            let plain = mp4_track(Some(44_100), Some(config(2, 4)));
            assert!(!is_aac_plus(&plain, 44_100, true));
        }

        #[test]
        fn a_config_with_escape_codes_is_read() {
            // Object type 42 (USAC) after the escape 31, then an explicit
            // 24-bit rate of 24000 Hz after the rate index 15
            let bits: u64 = (31 << 43) | (10 << 37) | (15 << 33) | (24_000 << 9);
            let config = &bits.to_be_bytes()[2..];
            assert_eq!(audio_specific_config(config), Some((42, 24_000)));
            // USAC (xHE-AAC) shows as plain AAC, whatever rate it plays at
            let track = mp4_track(Some(48_000), Some(Box::from(config)));
            assert!(!is_aac_plus(&track, 48_000, true));
        }

        #[test]
        fn a_new_track_keeps_the_aac_plus_name() {
            if !he_aac_plays() {
                return;
            }
            let stream = adts(AudioObjectType::Mpeg4HeAac, 64_000, 44_100, true);
            let mut source =
                SymphoniaSource::new_with_hint(Cursor::new(stream), Some("aac")).unwrap();
            let label = source.codec_label();
            assert_eq!(source.codec_name(), "AAC+");
            // As after the demuxer's ResetRequired: the same stream, a new
            // decoder, named again from its first packet
            source.reset_track().unwrap();
            assert!(source.decode_next_packet());
            assert_eq!(source.codec_name(), "AAC+");
            assert_eq!(*label.lock().unwrap(), "AAC+");
        }

        #[test]
        fn the_name_follows_the_rate_the_stream_decodes_at() {
            let stream = adts(AudioObjectType::Mpeg4LowComplexity, 128_000, 44_100, true);
            let mut source =
                SymphoniaSource::new_with_hint(Cursor::new(stream), Some("aac")).unwrap();
            let label = source.codec_label();
            assert_eq!(*label.lock().unwrap(), "AAC");
            // An HLS stream moving to HE-AAC on the same track: the track
            // still declares 22.05 kHz, and SBR doubles it
            source.codec_params.sample_rate = Some(22_050);
            source.sample_rate = 44_100;
            source.named_at_rate = 22_050;
            source.name_codec();
            assert_eq!(*label.lock().unwrap(), "AAC+");
            // And back to plain AAC at the rate it declares
            source.sample_rate = 22_050;
            source.name_codec();
            assert_eq!(source.codec_name(), "AAC");
            assert_eq!(*label.lock().unwrap(), "AAC");
        }

        #[test]
        fn a_broken_config_falls_back_to_the_track_rate() {
            let track = mp4_track(Some(22_050), Some(Box::new([0x12])));
            assert!(is_aac_plus(&track, 44_100, true));
            assert!(!is_aac_plus(&track, 22_050, true));
            let unknown = mp4_track(None, None);
            assert!(!is_aac_plus(&unknown, 44_100, true));
        }
    }

    // --- Garbage from the demuxer ---

    mod demux_errors {
        use super::*;
        use symphonia::core::errors::{Error, Result};
        use symphonia::core::formats::{FormatInfo, MediaInfo, SeekMode, SeekTo, SeekedTo, Track};
        use symphonia::core::io::MediaSourceStream;
        use symphonia::core::meta::Metadata;
        use symphonia::core::packet::Packet;

        /// A demuxer that reports `errors` unreadable frames after its
        /// `after`-th packet
        struct Garbled {
            inner: ProbedFormat,
            after: usize,
            errors: u32,
            packets: usize,
        }

        impl FormatReader for Garbled {
            fn format_info(&self) -> &FormatInfo {
                self.inner.format_info()
            }
            fn media_info(&self) -> &MediaInfo {
                self.inner.media_info()
            }
            fn metadata(&mut self) -> Metadata<'_> {
                self.inner.metadata()
            }
            fn seek(&mut self, mode: SeekMode, to: SeekTo) -> Result<SeekedTo> {
                self.inner.seek(mode, to)
            }
            fn tracks(&self) -> &[Track] {
                self.inner.tracks()
            }
            fn next_packet(&mut self) -> Result<Option<Packet>> {
                if self.packets == self.after && self.errors > 0 {
                    self.errors -= 1;
                    return Err(Error::DecodeError("adts: invalid sample rate"));
                }
                self.packets += 1;
                self.inner.next_packet()
            }
            fn into_inner<'s>(self: Box<Self>) -> MediaSourceStream<'s>
            where
                Self: 's,
            {
                self.inner.into_inner()
            }
        }

        /// One second of a 44.1 kHz mono WAV whose demuxer reports
        /// `errors` unreadable frames after its third packet
        fn garbled_source(errors: u32) -> SymphoniaSource {
            let samples: Vec<i16> = (0..44100).map(|i| (i % 1000) as i16).collect();
            let wav = make_wav(44100, 1, &samples);
            let probed = start_probe(Cursor::new(wav), Some("wav".into()))
                .unwrap()
                .recv()
                .unwrap()
                .unwrap();
            let garbled = Garbled {
                inner: probed,
                after: 3,
                errors,
                packets: 0,
            };
            SymphoniaSource::from_probed(Box::new(garbled)).unwrap()
        }

        #[test]
        fn a_stretch_of_garbage_is_skipped() {
            let source = garbled_source(20);
            let slot = source.error_slot();
            let stats = source.decoder_stats();
            assert_eq!(source.count(), 44100, "every sample still plays");
            assert!(slot.lock().unwrap().is_none(), "no error");
            assert_eq!(
                stats
                    .decode_errors
                    .load(std::sync::atomic::Ordering::SeqCst),
                20
            );
        }

        #[test]
        fn nothing_but_garbage_ends_the_stream_with_the_reason() {
            let source = garbled_source(u32::MAX);
            let slot = source.error_slot();
            let played = source.count();
            assert!(played > 0 && played < 44100, "played {played}");
            let err = slot.lock().unwrap().clone().expect("an error");
            assert!(err.contains("invalid sample rate"), "{err}");
            assert!(err.contains("100 unreadable frames in a row"), "{err}");
        }
    }
}
