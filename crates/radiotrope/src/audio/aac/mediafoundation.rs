//! Windows' own AAC decoder (Media Foundation)
//!
//! Windows 10 and 11 decode AAC, HE-AAC and HE-AAC v2 with the "Microsoft
//! AAC Audio Decoder MFT", so on Windows AAC+ needs no libfdk-aac. A
//! Symphonia decoder on top of it, fed one access unit a call as the
//! demuxers hand them over.
//!
//! - The decoder is given the AAC-LC core's 2-byte config, whatever the
//!   track's own config is, and finds SBR and Parametric Stereo in the
//!   frames. Its output rate (doubled by SBR) and channels (stereo from
//!   PS) show in the buffers it gives.
//! - It puts out at most 48 kHz. A stream above that, surround, and
//!   profiles other than AAC-LC with SBR and PS go to libfdk-aac if it
//!   loads, or else to the built-in decoder.
//! - Windows N and KN have no Media Foundation unless the Media Feature
//!   Pack is installed. The program must still start there, so it does
//!   not import `mfplat.dll`: see `sys`.
//! - Output lags input by one access unit: the decoder looks one ahead.
//!   The last one of a stream is not drained (about 23 to 46 ms, at the
//!   end of a stream only).

mod media_type;
mod sys;
mod transform;

use std::collections::VecDeque;
use std::sync::OnceLock;

use symphonia::core::audio::layouts::{CHANNEL_LAYOUT_MONO, CHANNEL_LAYOUT_STEREO};
use symphonia::core::audio::{
    AsGenericAudioBufferRef, Audio, AudioBuffer, AudioMut, AudioSpec, GenericAudioBufferRef,
};
use symphonia::core::codecs::audio::well_known::profiles::{
    CODEC_PROFILE_AAC_HE, CODEC_PROFILE_AAC_HE_V2, CODEC_PROFILE_AAC_LC,
};
use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia::core::codecs::audio::{
    AudioCodecParameters, AudioDecoder, AudioDecoderOptions, FinalizeResult,
};
use symphonia::core::codecs::registry::{RegisterableAudioDecoder, SupportedAudioCodec};
use symphonia::core::codecs::CodecInfo;
use symphonia::core::errors::{decode_error, Result};
use symphonia::core::io::{BitReaderLtr, ReadBitsLtr};
use symphonia::core::packet::PacketRef;
// The two macros name the crate they come from
use symphonia::core as symphonia_core;
use symphonia::core::{codec_profile, support_audio_codec};

use self::media_type::Format;
use self::sys::Mf;
use self::transform::Transform;
use super::{lc_config, open_fallback, AAC_SAMPLE_RATES, AOT_AAC_LC, AOT_PS, AOT_SBR};

/// The core rates the decoder takes: the rates it puts out are 8 to
/// 48 kHz, "after SBR is applied" (Microsoft's "AAC Decoder" page)
const CORE_RATES: [u32; 9] = [8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000];

/// The sync word of a backward-compatible extension in an AAC-LC config
const SYNC_EXTENSION: u32 = 0x2B7;

/// The frames a decode can give: a few output samples of 2048
const MAX_FRAMES: usize = 4 * 2048;

/// The most trims kept for audio that hasn't come out. The decoder holds
/// one packet; one it drops without an error leaves its trim behind, and
/// a stream of those must not grow the list for good.
const MAX_TRIMS: usize = 16;

/// What a track declares: its AAC-LC core
#[derive(Clone, Copy, Debug, PartialEq)]
struct Declared {
    /// The core's rate and channels
    rate: u32,
    channels: u32,
    /// The config names SBR or PS outright
    sbr: bool,
}

impl Declared {
    /// From the track's AudioSpecificConfig (MP4, fMP4) or, for ADTS, from
    /// the rate and channels of its headers. An error for what this
    /// decoder doesn't play.
    fn of(params: &AudioCodecParameters) -> std::result::Result<Self, &'static str> {
        let (rate_index, channels, sbr) = match params.extra_data.as_deref() {
            Some(config) => Self::read_config(config)?,
            None => {
                let rate = params.sample_rate.ok_or("no rate")?;
                let index = AAC_SAMPLE_RATES
                    .iter()
                    .position(|&r| r == rate)
                    .ok_or("a rate outside AAC's table")?;
                let channels = params.channels.as_ref().ok_or("no channels")?.count();
                (index as u32, channels as u32, false)
            }
        };
        let rate = *AAC_SAMPLE_RATES
            .get(rate_index as usize)
            .ok_or("a rate outside AAC's table")?;
        if !CORE_RATES.contains(&rate) {
            return Err("a rate Windows' decoder doesn't play");
        }
        if sbr && rate > 24_000 {
            return Err("AAC+ above 48 kHz");
        }
        if !(1..=2).contains(&channels) {
            return Err("not mono or stereo");
        }
        Ok(Self {
            rate,
            channels,
            sbr,
        })
    }

    /// The core's rate index and channel configuration, and whether SBR
    /// is named, from an AudioSpecificConfig: AAC-LC, with or without a
    /// backward-compatible SBR extension, or HE-AAC (v2) named first
    fn read_config(config: &[u8]) -> std::result::Result<(u32, u32, bool), &'static str> {
        const SHORT: &str = "a config cut short";
        let mut bits = BitReaderLtr::new(config);
        let mut read = |width| bits.read_bits_leq32(width).map_err(|_| SHORT);
        let object_type = read(5)?;
        // (Index 15 says a 24-bit rate follows: not one of AAC's own)
        let rate_index = read(4)?;
        if rate_index == 15 {
            return Err("an explicit rate");
        }
        let channels = read(4)?;
        let sbr = match object_type {
            AOT_AAC_LC => false,
            AOT_SBR | AOT_PS => {
                // SBR's rate, then the core's own object type
                if read(4)? == 15 {
                    read(24)?;
                }
                if read(5)? != AOT_AAC_LC {
                    return Err("not AAC-LC under SBR");
                }
                true
            }
            _ => return Err("not AAC-LC"),
        };
        // GASpecificConfig: 960-sample frames are not for this decoder
        if read(1)? == 1 {
            return Err("960-sample frames");
        }
        if read(1)? == 1 {
            read(14)?; // coreCoderDelay
        }
        read(1)?; // extensionFlag (0 for AAC-LC)
        if channels == 0 {
            // A program config element follows: not mono or stereo here
            return Ok((rate_index, channels, sbr));
        }
        // A backward-compatible extension may name SBR after the core
        let mut extension = || -> std::result::Result<bool, &'static str> {
            Ok(read(11)? == SYNC_EXTENSION && read(5)? == AOT_SBR && read(1)? == 1)
        };
        let named = !sbr && extension().unwrap_or(false);
        Ok((rate_index, channels, sbr || named))
    }

    /// The 2-byte config the decoder is given: the core alone. Never the
    /// track's own bytes: the decoder errs on extensions it doesn't know
    /// (Firefox cuts them for that reason), and finds SBR and PS itself.
    fn config(&self) -> Vec<u8> {
        lc_config(self.rate, self.channels)
    }
}

/// Media Foundation with Windows' AAC decoder in it, if this Windows has
/// it: the first call finds out, and says in the log why not
pub(super) fn system() -> Option<&'static Mf> {
    static SYSTEM: OnceLock<Option<&'static Mf>> = OnceLock::new();
    *SYSTEM.get_or_init(|| match find() {
        Ok(mf) => Some(mf),
        Err(error) => {
            log::debug!("Media Foundation: {error}");
            log::info!(
                "AAC decoder: no Media Foundation on this Windows (an N edition? \
                     Install the Media Feature Pack: Settings > Apps > Optional features)"
            );
            None
        }
    })
}

/// Starts Media Foundation and makes a decoder for plain AAC, the one
/// thing every stream needs.
///
/// On a thread of its own: the answer is kept for as long as the program
/// runs, so it must not depend on the thread that asks first. One in a
/// single-threaded apartment (the UI's) gets no decoder, and would turn
/// Media Foundation off for every stream.
fn find() -> std::result::Result<&'static Mf, String> {
    let find = || {
        let mf = sys::media_foundation().ok_or("no Media Foundation")?;
        Transform::new(mf, 44_100, 2, &lc_config(44_100, 2)).map(|_| mf)
    };
    std::thread::Builder::new()
        .name("media-foundation".to_string())
        .spawn(find)
        .map_err(|error| format!("no thread to start it on: {error}"))?
        .join()
        .map_err(|_| "starting it panicked".to_string())?
}

/// One stream decoded by Windows' AAC decoder
struct MfDecoder {
    params: AudioCodecParameters,
    transform: Transform,
    /// The trims of the packets handed in whose audio hasn't come out yet
    /// (the decoder looks one packet ahead): each applies to its own audio
    trims: VecDeque<(usize, usize)>,
    /// The samples decoded from one packet, interleaved, and their format
    pcm: Vec<f32>,
    pcm_format: Option<Format>,
    buf: AudioBuffer<f32>,
}

impl MfDecoder {
    fn open(params: &AudioCodecParameters) -> std::result::Result<Self, String> {
        let declared = Declared::of(params).map_err(str::to_string)?;
        let mf = system().ok_or("no Media Foundation")?;
        let transform = Transform::new(mf, declared.rate, declared.channels, &declared.config())?;
        let format = transform.format();
        Ok(Self {
            params: params.clone(),
            transform,
            trims: VecDeque::new(),
            pcm: Vec::with_capacity(MAX_FRAMES * 2),
            pcm_format: None,
            buf: AudioBuffer::new(Self::spec(format), MAX_FRAMES),
        })
    }

    fn spec(format: Format) -> AudioSpec {
        let channels = match format.channels {
            1 => CHANNEL_LAYOUT_MONO,
            _ => CHANNEL_LAYOUT_STEREO,
        };
        AudioSpec::new(format.rate, channels)
    }

    /// Keeps the trim of a packet handed in, for when its audio comes out
    fn expect(trims: &mut VecDeque<(usize, usize)>, trim: (usize, usize)) {
        trims.push_back(trim);
        if trims.len() > MAX_TRIMS {
            trims.pop_front();
        }
    }

    /// Adds one output sample to `pcm`, less the trim of its packet. A
    /// new format drops what came before it in this packet: it is the
    /// decoder's first output, at the core's rate, before it found SBR.
    fn take(
        trims: &mut VecDeque<(usize, usize)>,
        pcm: &mut Vec<f32>,
        pcm_format: &mut Option<Format>,
        format: Format,
        samples: &[f32],
    ) {
        let (trim_start, trim_end) = trims.pop_front().unwrap_or((0, 0));
        if *pcm_format != Some(format) {
            if !pcm.is_empty() {
                log::debug!(
                    "AAC: Media Foundation moved to {} Hz, {} ch; {} frames dropped",
                    format.rate,
                    format.channels,
                    pcm.len() / pcm_format.map_or(1, |f| f.channels as usize)
                );
                pcm.clear();
            }
            *pcm_format = Some(format);
        }
        let channels = format.channels as usize;
        let frames = samples.len() / channels;
        let start = trim_start.min(frames);
        let end = frames - trim_end.min(frames - start);
        pcm.extend_from_slice(&samples[start * channels..end * channels]);
    }

    fn failed(&mut self, error: &str) -> Result<GenericAudioBufferRef<'_>> {
        log::debug!("AAC: Media Foundation: {error}");
        self.transform.flush();
        self.trims.clear();
        decode_error("aac: Media Foundation could not decode the frame")
    }
}

impl AudioDecoder for MfDecoder {
    fn reset(&mut self) {
        // A jump in the stream
        self.transform.flush();
        self.trims.clear();
    }

    fn codec_info(&self) -> &CodecInfo {
        &MfAac::supported_codecs()[0].info
    }

    fn codec_params(&self) -> &AudioCodecParameters {
        &self.params
    }

    fn decode_ref(&mut self, packet: &PacketRef) -> Result<GenericAudioBufferRef<'_>> {
        if let Err(error) = self.transform.push(packet.data) {
            return self.failed(&error);
        }
        let trim = (
            packet.trim_start.get() as usize,
            packet.trim_end.get() as usize,
        );
        Self::expect(&mut self.trims, trim);
        self.pcm.clear();
        self.pcm_format = None;
        let (trims, pcm, pcm_format) = (&mut self.trims, &mut self.pcm, &mut self.pcm_format);
        if let Err(error) = self
            .transform
            .pull(|format, samples| Self::take(trims, pcm, pcm_format, format, samples))
        {
            return self.failed(&error);
        }

        let format = self.pcm_format.unwrap_or(self.transform.format());
        let channels = format.channels as usize;
        let frames = self.pcm.len() / channels;
        let spec = Self::spec(format);
        if self.buf.spec() != &spec || self.buf.capacity() < frames {
            self.buf = AudioBuffer::new(spec, frames.max(MAX_FRAMES));
        }
        self.buf.clear();
        self.buf.render_uninit(Some(frames));
        let pcm = &self.pcm[..frames * channels];
        self.buf.copy_from_slice_interleaved(&pcm);
        Ok(self.buf.as_generic_audio_buffer_ref())
    }

    fn finalize(&mut self) -> FinalizeResult {
        FinalizeResult::default()
    }

    fn last_decoded(&self) -> GenericAudioBufferRef<'_> {
        self.buf.as_generic_audio_buffer_ref()
    }
}

/// AAC and AAC+ by Windows' own decoder. A stream it turns down goes to
/// libfdk-aac if that loads, or else to the built-in decoder.
pub(super) struct MfAac(MfDecoder);

impl AudioDecoder for MfAac {
    fn reset(&mut self) {
        self.0.reset();
    }

    fn codec_info(&self) -> &CodecInfo {
        self.0.codec_info()
    }

    fn codec_params(&self) -> &AudioCodecParameters {
        self.0.codec_params()
    }

    fn decode_ref(&mut self, packet: &PacketRef) -> Result<GenericAudioBufferRef<'_>> {
        self.0.decode_ref(packet)
    }

    fn finalize(&mut self) -> FinalizeResult {
        self.0.finalize()
    }

    fn last_decoded(&self) -> GenericAudioBufferRef<'_> {
        self.0.last_decoded()
    }
}

impl RegisterableAudioDecoder for MfAac {
    fn try_registry_new(
        params: &AudioCodecParameters,
        opts: &AudioDecoderOptions,
    ) -> Result<Box<dyn AudioDecoder>> {
        match MfDecoder::open(params) {
            Ok(decoder) => Ok(Box::new(Self(decoder))),
            Err(error) => {
                log::warn!("AAC: not playing with Media Foundation ({error})");
                open_fallback(params, opts)
            }
        }
    }

    fn supported_codecs() -> &'static [SupportedAudioCodec] {
        &[support_audio_codec!(
            CODEC_ID_AAC,
            "aac",
            "Advanced Audio Coding",
            &[
                codec_profile!(CODEC_PROFILE_AAC_LC, "aac-lc", "Low Complexity"),
                codec_profile!(CODEC_PROFILE_AAC_HE, "aac-he", "High Efficiency"),
                codec_profile!(CODEC_PROFILE_AAC_HE_V2, "aac-he-v2", "High Efficiency V2"),
            ]
        )]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adts_track(rate: u32, stereo: bool) -> AudioCodecParameters {
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_ID_AAC)
            .with_sample_rate(rate)
            .with_channels(if stereo {
                CHANNEL_LAYOUT_STEREO
            } else {
                CHANNEL_LAYOUT_MONO
            });
        params
    }

    fn mp4_track(config: &[u8]) -> AudioCodecParameters {
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_ID_AAC)
            .with_sample_rate(44_100)
            .with_extra_data(config.into());
        params
    }

    /// Bits, written left to right
    fn bits(fields: &[(u64, u32)]) -> Vec<u8> {
        let (mut value, mut len) = (0u64, 0u32);
        for &(field, width) in fields {
            value = (value << width) | field;
            len += width;
        }
        let bytes = len.div_ceil(8) as usize;
        (value << (bytes as u32 * 8 - len)).to_be_bytes()[8 - bytes..].to_vec()
    }

    /// A config that names SBR (5) or PS (29) first, over an AAC-LC core
    /// at 22.05 kHz that plays at 44.1 kHz
    fn hierarchical(object_type: u64, channels: u64) -> Vec<u8> {
        bits(&[
            (object_type, 5),
            (7, 4),
            (channels, 4),
            (4, 4),
            (2, 5),
            (0, 3),
        ])
    }

    /// AAC-LC at 22.05 kHz with a backward-compatible SBR extension
    fn backward_compatible() -> Vec<u8> {
        bits(&[
            (2, 5),
            (7, 4),
            (2, 4),
            (0, 3),
            (0x2B7, 11),
            (5, 5),
            (1, 1),
            (4, 4),
        ])
    }

    #[test]
    fn a_track_declares_its_core() {
        let adts = Declared::of(&adts_track(22_050, true)).unwrap();
        assert_eq!((adts.rate, adts.channels, adts.sbr), (22_050, 2, false));
        let plain = Declared::of(&mp4_track(&[0x12, 0x10])).unwrap();
        assert_eq!((plain.rate, plain.channels, plain.sbr), (44_100, 2, false));
        for config in [hierarchical(5, 2), backward_compatible()] {
            let he = Declared::of(&mp4_track(&config)).unwrap();
            assert_eq!(
                (he.rate, he.channels, he.sbr),
                (22_050, 2, true),
                "{config:02x?}"
            );
        }
        let v2 = Declared::of(&mp4_track(&hierarchical(29, 1))).unwrap();
        assert_eq!((v2.rate, v2.channels, v2.sbr), (22_050, 1, true));
    }

    #[test]
    fn the_decoder_always_gets_the_cores_two_bytes() {
        for config in [
            vec![0x12, 0x10],
            hierarchical(5, 2),
            hierarchical(29, 1),
            backward_compatible(),
        ] {
            let declared = Declared::of(&mp4_track(&config)).unwrap();
            let core = declared.config();
            assert_eq!(core.len(), 2, "{config:02x?}");
            assert_eq!(core, lc_config(declared.rate, declared.channels));
        }
        assert_eq!(
            Declared::of(&mp4_track(&hierarchical(5, 2)))
                .unwrap()
                .config(),
            [0x13, 0x90]
        );
    }

    #[test]
    fn what_this_decoder_does_not_play_is_left_to_the_others() {
        let refused = |params: &AudioCodecParameters| Declared::of(params).err();
        // 5.1 (channel configuration 6), and a program config element (0)
        assert_eq!(
            refused(&mp4_track(&[0x12, 0x30])),
            Some("not mono or stereo")
        );
        assert_eq!(
            refused(&mp4_track(&[0x12, 0x00])),
            Some("not mono or stereo")
        );
        // USAC (object type 42, written with the escape 31), Main (1)
        assert_eq!(refused(&mp4_track(&[0xF9, 0x48, 0x80])), Some("not AAC-LC"));
        assert_eq!(refused(&mp4_track(&[0x0A, 0x10])), Some("not AAC-LC"));
        // An explicit rate, a config cut short
        assert!(refused(&mp4_track(&[0x17, 0x80, 0x5D, 0xC0, 0x10])).is_some());
        assert!(refused(&mp4_track(&[0x12])).is_some());
        assert!(refused(&mp4_track(&hierarchical(5, 2)[..2])).is_some());
        // 960-sample frames
        assert_eq!(
            refused(&mp4_track(&[0x12, 0x14])),
            Some("960-sample frames")
        );
        // Rates above 48 kHz, and 7.35 kHz
        for rate in [64_000, 88_200, 96_000, 7_350] {
            assert!(refused(&adts_track(rate, true)).is_some(), "{rate}");
        }
        assert!(refused(&adts_track(12_345, true)).is_some());
        // AAC+ over a 32 kHz core would play at 64 kHz
        let sbr_over_32k = bits(&[(5, 5), (5, 4), (2, 4), (2, 4), (2, 5), (0, 3)]);
        assert_eq!(
            refused(&mp4_track(&sbr_over_32k)),
            Some("AAC+ above 48 kHz")
        );
        // Every rate it plays
        for rate in CORE_RATES {
            assert!(Declared::of(&adts_track(rate, false)).is_ok(), "{rate}");
        }
    }

    #[test]
    fn the_trim_of_a_packet_applies_to_its_own_output() {
        // The decoder looks a packet ahead: the first packet's audio comes
        // out with the second one, and takes the first packet's trim
        let mut trims = VecDeque::from([(2, 0), (0, 1)]);
        let (mut pcm, mut format) = (Vec::new(), None);
        let stereo = Format {
            rate: 44_100,
            channels: 2,
        };
        let samples: Vec<f32> = (0..8).map(|n| n as f32).collect();
        MfDecoder::take(&mut trims, &mut pcm, &mut format, stereo, &samples);
        assert_eq!(pcm, [4.0, 5.0, 6.0, 7.0], "two frames off the start");
        MfDecoder::take(&mut trims, &mut pcm, &mut format, stereo, &samples);
        assert_eq!(pcm[4..], [0.0, 1.0, 2.0, 3.0, 4.0, 5.0], "one off the end");
        // Audio past the trims known is kept whole
        MfDecoder::take(&mut trims, &mut pcm, &mut format, stereo, &samples);
        assert_eq!(pcm.len(), 4 + 6 + 8);
        // A new format starts the packet's audio over
        let doubled = Format {
            rate: 88_200,
            ..stereo
        };
        MfDecoder::take(&mut trims, &mut pcm, &mut format, doubled, &samples[..4]);
        assert_eq!((pcm.len(), format), (4, Some(doubled)));
        // Packets whose audio never comes out leave only a few trims
        for n in 0..100 {
            MfDecoder::expect(&mut trims, (n, 0));
        }
        assert_eq!(trims.len(), MAX_TRIMS);
        assert_eq!(trims.back(), Some(&(99, 0)));
    }

    // --- with Windows' decoder ---

    /// The access units of a test stream (`tests/fixtures/aac`), with
    /// their ADTS headers off, as the demuxer hands them over
    fn access_units(name: &str) -> Vec<Vec<u8>> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/aac")
            .join(name);
        let stream = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let mut units = Vec::new();
        let mut at = 0;
        while at + 7 <= stream.len() {
            let header = &stream[at..];
            let len = ((header[3] as usize & 3) << 11)
                | ((header[4] as usize) << 3)
                | (header[5] as usize >> 5);
            let skip = if header[1] & 1 == 1 { 7 } else { 9 };
            units.push(stream[at + skip..at + len].to_vec());
            at += len;
        }
        units
    }

    /// A decoder for `track`, or `None` (saying so) without Media
    /// Foundation
    fn open(track: &AudioCodecParameters) -> Option<MfDecoder> {
        if system().is_none() {
            eprintln!("skipped: Media Foundation is not on this system");
            return None;
        }
        Some(MfDecoder::open(track).unwrap())
    }

    /// The frames `decoder` gives for `units`, and its last format
    fn play(decoder: &mut MfDecoder, units: &[Vec<u8>]) -> (usize, AudioSpec) {
        let mut frames = 0;
        for unit in units {
            let packet = PacketRef::new(0, 0u32.into(), 1024u32.into(), unit);
            frames += decoder.decode_ref(&packet).unwrap().frames();
        }
        (frames, decoder.last_decoded().spec().clone())
    }

    #[test]
    fn plain_aac_and_aac_plus_play() {
        let cases = [
            ("lc-128k-44100-stereo.aac", 44_100, 44_100),
            ("he-64k-44100-stereo.aac", 22_050, 44_100),
            ("hev2-32k-44100-stereo.aac", 22_050, 44_100),
        ];
        for (name, core, played) in cases {
            let Some(mut decoder) = open(&adts_track(core, true)) else {
                return;
            };
            let units = access_units(name);
            let (frames, spec) = play(&mut decoder, &units);
            assert_eq!(spec.rate(), played, "{name}");
            assert_eq!(spec.channels().count(), 2, "{name}");
            let secs = frames as f32 / played as f32;
            assert!((1.4..1.7).contains(&secs), "{name}: {secs} s");
        }
    }

    #[test]
    fn noise_is_not_audio_and_the_decoder_goes_on() {
        let Some(mut decoder) = open(&adts_track(44_100, true)) else {
            return;
        };
        let noise: Vec<u8> = (0..300u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        // Whatever it makes of each packet (nothing, an error, or
        // silence), it must not crash
        for _ in 0..12 {
            let packet = PacketRef::new(0, 0u32.into(), 1024u32.into(), &noise);
            if let Ok(decoded) = decoder.decode_ref(&packet) {
                assert!(decoded.frames() <= MAX_FRAMES);
            }
        }
        // Then real audio plays
        let (frames, spec) = play(&mut decoder, &access_units("lc-128k-44100-stereo.aac"));
        assert_eq!(spec.rate(), 44_100);
        assert!(frames > 44_100, "{frames} frames");
    }

    #[test]
    fn a_reset_drops_what_the_decoder_holds_and_it_goes_on() {
        let Some(mut decoder) = open(&adts_track(22_050, true)) else {
            return;
        };
        let units = access_units("he-64k-44100-stereo.aac");
        let (half, _) = units.split_at(units.len() / 2);
        play(&mut decoder, half);
        decoder.reset();
        assert!(decoder.trims.is_empty());
        let (frames, spec) = play(&mut decoder, &units);
        assert_eq!(spec.rate(), 44_100);
        let secs = frames as f32 / 44_100.0;
        assert!((1.4..1.7).contains(&secs), "{secs} s after the reset");
    }

    #[test]
    fn made_on_one_thread_decoded_on_another() {
        // As the program does: made on the probe thread, used on the
        // decode thread
        let Some(decoder) = open(&adts_track(22_050, true)) else {
            return;
        };
        let units = access_units("he-64k-44100-stereo.aac");
        let (frames, spec) = std::thread::spawn(move || {
            let mut decoder = decoder;
            play(&mut decoder, &units)
        })
        .join()
        .unwrap();
        assert_eq!(spec.rate(), 44_100);
        assert!(frames > 44_100, "{frames} frames");
    }

    #[test]
    fn the_trims_kept_stay_in_step_with_the_decoder() {
        let Some(mut decoder) = open(&adts_track(44_100, true)) else {
            return;
        };
        let units = access_units("lc-128k-44100-stereo.aac");
        play(&mut decoder, &units);
        // One packet held by the decoder, one trim kept for it
        assert_eq!(decoder.trims.len(), 1);
        // And never more than the few it can hold, however long it plays
        // and whatever it drops (the stream again, from its start)
        for _ in 0..3 {
            for unit in &units {
                let packet = PacketRef::new(0, 0u32.into(), 1024u32.into(), unit);
                let _ = decoder.decode_ref(&packet);
                assert!(decoder.trims.len() <= MAX_TRIMS);
            }
        }
    }

    #[test]
    fn an_empty_packet_is_an_error_and_the_decoder_goes_on() {
        let Some(mut decoder) = open(&adts_track(44_100, true)) else {
            return;
        };
        let packet = PacketRef::new(0, 0u32.into(), 1024u32.into(), &[]);
        assert!(decoder.decode_ref(&packet).is_err());
        let (frames, _) = play(&mut decoder, &access_units("lc-128k-44100-stereo.aac"));
        assert!(frames > 44_100, "{frames} frames");
    }

    #[test]
    fn media_foundation_is_found_from_a_single_threaded_apartment_too() {
        use windows::Win32::System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
        };
        if system().is_none() {
            eprintln!("skipped: Media Foundation is not on this system");
            return;
        }
        // The first to ask may be the UI's thread: the answer is the same
        let found = std::thread::spawn(|| {
            // SAFETY: this thread's own apartment, left before it ends
            unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                let found = find().map(|_| ());
                CoUninitialize();
                found
            }
        })
        .join()
        .unwrap();
        assert_eq!(found, Ok(()));
    }

    #[test]
    fn a_thread_in_a_single_threaded_apartment_is_turned_down() {
        use windows::Win32::System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
        };
        if system().is_none() {
            eprintln!("skipped: Media Foundation is not on this system");
            return;
        }
        let opened = std::thread::spawn(|| {
            // SAFETY: this thread's own apartment, left before it ends
            unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                let opened = MfDecoder::open(&adts_track(44_100, true)).map(|_| ());
                CoUninitialize();
                opened
            }
        })
        .join()
        .unwrap();
        let error = opened.unwrap_err();
        assert!(error.contains("single-threaded apartment"), "{error}");
    }
}
