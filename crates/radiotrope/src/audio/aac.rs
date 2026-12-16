//! Which AAC decoder plays a stream
//!
//! AAC-LC is decoded by Symphonia's own decoder, which is part of the
//! program. AAC+ (HE-AAC v1 and v2: SBR and Parametric Stereo) needs more:
//!
//! - On macOS the system decodes it: AudioToolbox's AAC decoders are part
//!   of every Mac, so AAC and AAC+ play through them with nothing to
//!   install.
//! - On Windows too: Media Foundation's AAC decoder is part of Windows 10
//!   and 11, except the N and KN editions without the Media Feature Pack.
//! - Elsewhere it takes the Fraunhofer FDK AAC library. Its licence
//!   doesn't go with the GPL, so the program doesn't contain it: with the
//!   `system-fdk` feature it looks for the system's `libfdk-aac` when it
//!   first plays AAC, and uses it if it is there and decodes HE-AAC.
//!
//! Otherwise the built-in decoder plays the AAC-LC core of the stream: an
//! AAC+ station still plays, at half the bandwidth (and in mono for HE-AAC
//! v2).
//!
//! The order on macOS is AudioToolbox, then libfdk-aac if it loads (for a
//! stream AudioToolbox turns down), then the built-in decoder. On Windows
//! it is Media Foundation, then libfdk-aac (an `fdk-aac.dll` next to the
//! program), then the built-in decoder. `--aac-decoder` in each program,
//! or `RADIOTROPE_AAC_DECODER` (`audiotoolbox`, `mediafoundation`, `fdk` or
//! `built-in`), picks one of those that the system has, to compare them.
//!
//! Without the feature there is no FDK code in the program at all.

use std::fmt;
use std::sync::OnceLock;

use symphonia::core::audio::GenericAudioBufferRef;
use symphonia::core::codecs::audio::well_known::profiles::{
    CODEC_PROFILE_AAC_HE, CODEC_PROFILE_AAC_LC,
};
use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia::core::codecs::audio::{
    AudioCodecParameters, AudioDecoder, AudioDecoderOptions, FinalizeResult,
};
use symphonia::core::codecs::registry::{
    CodecRegistry, RegisterableAudioDecoder, SupportedAudioCodec,
};
use symphonia::core::codecs::CodecInfo;
use symphonia::core::errors::Result;
use symphonia::core::io::{BitReaderLtr, ReadBitsLtr};
use symphonia::core::packet::PacketRef;
// The two macros name the crate they come from
use symphonia::core as symphonia_core;
use symphonia::core::{codec_profile, support_audio_codec};
use symphonia::default::codecs::AacDecoder as SymphoniaAac;

#[cfg(target_os = "macos")]
mod audiotoolbox;
#[cfg(feature = "system-fdk")]
mod fdk;
#[cfg(windows)]
mod mediafoundation;

/// The AAC decoder in use
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AacDecoderKind {
    /// macOS's own decoders (AudioToolbox): AAC and AAC+
    AudioToolbox,
    /// Windows' own decoder (Media Foundation): AAC and AAC+
    MediaFoundation,
    /// The system's libfdk-aac, loaded at run time: AAC and AAC+
    FdkSystem,
    /// The decoder in the program: AAC-LC only
    BuiltIn,
}

impl AacDecoderKind {
    /// The name to show: "AudioToolbox (macOS)", "Media Foundation
    /// (Windows)", "FDK (system)" or "built-in AAC-LC"
    pub fn label(self) -> &'static str {
        match self {
            Self::AudioToolbox => "AudioToolbox (macOS)",
            Self::MediaFoundation => "Media Foundation (Windows)",
            Self::FdkSystem => "FDK (system)",
            Self::BuiltIn => "built-in AAC-LC",
        }
    }

    /// Whether AAC+ (HE-AAC v1 and v2) plays in full. If not, only its
    /// AAC-LC core does.
    pub fn decodes_he_aac(self) -> bool {
        self != Self::BuiltIn
    }

    /// The names `--aac-decoder` and `RADIOTROPE_AAC_DECODER` take, in
    /// any case. `mf` and `builtin` are also taken, for the second and the
    /// last.
    pub const NAMES: [&'static str; 4] = ["audiotoolbox", "mediafoundation", "fdk", "built-in"];

    /// The decoder `--aac-decoder` or `RADIOTROPE_AAC_DECODER` names
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "audiotoolbox" => Some(Self::AudioToolbox),
            "mediafoundation" | "mf" => Some(Self::MediaFoundation),
            "fdk" => Some(Self::FdkSystem),
            "built-in" | "builtin" => Some(Self::BuiltIn),
            _ => None,
        }
    }

    /// Whether this system has the decoder. Asking about FDK loads it,
    /// and asking about Media Foundation starts it.
    pub(super) fn available(self) -> bool {
        match self {
            Self::AudioToolbox => cfg!(target_os = "macos"),
            Self::MediaFoundation => {
                #[cfg(windows)]
                return mediafoundation::system().is_some();
                #[cfg(not(windows))]
                false
            }
            Self::FdkSystem => {
                #[cfg(feature = "system-fdk")]
                return fdk::system().is_some();
                #[cfg(not(feature = "system-fdk"))]
                false
            }
            Self::BuiltIn => true,
        }
    }

    /// The decoder to play with: `wanted` if the system has it, or else
    /// the best one it has. On macOS that is AudioToolbox and on Windows
    /// Media Foundation (if it is there), and libfdk-aac is not even
    /// looked for.
    fn choose(wanted: Option<Self>) -> Self {
        if let Some(wanted) = wanted {
            if wanted.available() {
                return wanted;
            }
            log::warn!("AAC decoder: no {wanted} on this system");
        }
        [Self::AudioToolbox, Self::MediaFoundation, Self::FdkSystem]
            .into_iter()
            .find(|kind| kind.available())
            .unwrap_or(Self::BuiltIn)
    }
}

impl fmt::Display for AacDecoderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// The variable that picks the decoder, to compare them
const DECODER_VARIABLE: &str = "RADIOTROPE_AAC_DECODER";

/// The decoder chosen, once it is
static CHOSEN: OnceLock<AacDecoderKind> = OnceLock::new();

/// The decoder `--aac-decoder` asked for
static PREFERRED: OnceLock<AacDecoderKind> = OnceLock::new();

/// Ask for the decoder `kind` (the programs' `--aac-decoder`). It beats
/// `RADIOTROPE_AAC_DECODER`, and like it, gives way to the usual choice
/// when the system lacks it. Call it before AAC first plays: `false` when
/// the decoder was chosen already, or one was asked for before.
pub fn prefer_aac_decoder(kind: AacDecoderKind) -> bool {
    CHOSEN.get().is_none() && PREFERRED.set(kind).is_ok()
}

/// The decoder asked for: by `--aac-decoder` (`preferred`), or else by
/// the variable's value, which is only warned about when it names none
fn wanted(preferred: Option<AacDecoderKind>, variable: Option<&str>) -> Option<AacDecoderKind> {
    if preferred.is_some() {
        return preferred;
    }
    let name = variable?;
    let kind = AacDecoderKind::from_name(name);
    if kind.is_none() {
        log::warn!("{DECODER_VARIABLE}={name}: not audiotoolbox, mediafoundation, fdk or built-in");
    }
    kind
}

/// Whether the decoder is chosen already. libfdk-aac loaded after that is
/// not the choice: it is for a stream the system's own decoder hands over,
/// and its loader says so in the log.
#[cfg(feature = "system-fdk")]
fn is_chosen() -> bool {
    CHOSEN.get().is_some()
}

/// The AAC decoder this program plays AAC with.
///
/// The first call finds it: AudioToolbox on macOS, Media Foundation on
/// Windows, or else the system's libfdk-aac if it loads (with the
/// `system-fdk` feature), or else the built-in decoder. The answer then
/// stays the same for as long as the program runs.
pub fn aac_decoder() -> AacDecoderKind {
    *CHOSEN.get_or_init(|| {
        let variable = std::env::var(DECODER_VARIABLE).ok();
        let wanted = wanted(PREFERRED.get().copied(), variable.as_deref());
        let kind = AacDecoderKind::choose(wanted);
        match kind {
            // FDK's loader said so when it loaded
            AacDecoderKind::FdkSystem => {}
            AacDecoderKind::BuiltIn if wanted != Some(AacDecoderKind::BuiltIn) => {
                match builtin_reason() {
                    Some(reason) => log::info!("AAC decoder: {kind} ({reason})"),
                    None => log::info!("AAC decoder: {kind}"),
                }
            }
            _ => log::info!("AAC decoder: {kind}"),
        }
        kind
    })
}

/// Why the built-in decoder plays when it wasn't asked for: libfdk-aac
/// did not load
fn builtin_reason() -> Option<&'static str> {
    #[cfg(feature = "system-fdk")]
    return fdk::not_loaded();
    #[cfg(not(feature = "system-fdk"))]
    None
}

/// The system library's version (FDK's AAC decoder module, such as
/// "3.2.0"), if it is the decoder in use
pub fn fdk_version() -> Option<&'static str> {
    #[cfg(feature = "system-fdk")]
    if aac_decoder() == AacDecoderKind::FdkSystem {
        return fdk::system().map(|fdk| fdk.version());
    }
    None
}

#[cfg(test)]
thread_local! {
    /// A test on this thread plays AAC with this decoder
    static FORCED: std::cell::Cell<Option<AacDecoderKind>> = const { std::cell::Cell::new(None) };
}

/// Run `f` with the decoder `kind`, which the system must have. It covers
/// decoders made on this thread.
#[cfg(test)]
pub(super) fn with_decoder<T>(kind: AacDecoderKind, f: impl FnOnce() -> T) -> T {
    let before = FORCED.replace(Some(kind));
    let result = f();
    FORCED.set(before);
    result
}

/// Run `f` with the built-in decoder only, as on a system without
/// libfdk-aac
#[cfg(test)]
pub(super) fn with_built_in_only<T>(f: impl FnOnce() -> T) -> T {
    with_decoder(AacDecoderKind::BuiltIn, f)
}

/// The decoder that new AAC tracks get
pub(super) fn active() -> AacDecoderKind {
    #[cfg(test)]
    if let Some(kind) = FORCED.get() {
        return kind;
    }
    aac_decoder()
}

/// Whether `decoder` decodes SBR: AAC+ plays in full with it. The
/// decoder that plays a stream, which is not always the one chosen: a
/// stream the system's decoder turns down goes to libfdk-aac or the
/// built-in decoder.
pub(super) fn decodes_sbr(decoder: &dyn AudioDecoder) -> bool {
    decoder
        .codec_info()
        .profiles
        .iter()
        .any(|profile| profile.profile == CODEC_PROFILE_AAC_HE)
}

/// Put the AAC decoder in use into `registry`, in place of Symphonia's
pub(super) fn register(registry: &mut CodecRegistry) {
    registry.register_audio_decoder::<BuiltInAac>();
    match active() {
        #[cfg(target_os = "macos")]
        AacDecoderKind::AudioToolbox => {
            registry.register_audio_decoder::<audiotoolbox::AppleAac>();
        }
        #[cfg(windows)]
        AacDecoderKind::MediaFoundation => {
            registry.register_audio_decoder::<mediafoundation::MfAac>();
        }
        #[cfg(feature = "system-fdk")]
        AacDecoderKind::FdkSystem => registry.register_audio_decoder::<fdk::FdkAac>(),
        _ => {}
    }
}

/// The decoder for a stream that the system's decoder (AudioToolbox, Media
/// Foundation) turned down: libfdk-aac if it loads, or else the built-in
/// one
#[cfg(any(target_os = "macos", windows))]
fn open_fallback(
    params: &AudioCodecParameters,
    opts: &AudioDecoderOptions,
) -> Result<Box<dyn AudioDecoder>> {
    #[cfg(feature = "system-fdk")]
    if fdk::system().is_some() {
        return fdk::FdkAac::try_registry_new(params, opts);
    }
    BuiltInAac::try_registry_new(params, opts)
}

/// Sampling rates by `samplingFrequencyIndex` (ISO/IEC 14496-3, 1.6.3.3)
pub(super) const AAC_SAMPLE_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

const AOT_AAC_LC: u32 = 2;
/// Audio object types that name SBR outright: HE-AAC and HE-AAC v2
pub(super) const AOT_SBR: u32 = 5;
pub(super) const AOT_PS: u32 = 29;
/// The sampling rate index that says a 24-bit rate follows
const RATE_ESCAPE: u32 = 15;

/// An AudioSpecificConfig for AAC-LC at `rate` with the channel
/// configuration `channels` (1: mono, 2: stereo, ... 7: 7.1)
fn lc_config(rate: u32, channels: u32) -> Vec<u8> {
    let mut bits = u64::from(AOT_AAC_LC);
    let mut len = 5;
    let mut put = |value: u32, width: u32| {
        bits = (bits << width) | u64::from(value);
        len += width;
    };
    match AAC_SAMPLE_RATES.iter().position(|&r| r == rate) {
        Some(index) => put(index as u32, 4),
        None => {
            put(RATE_ESCAPE, 4);
            put(rate & 0xFF_FFFF, 24);
        }
    }
    put(channels & 0xF, 4);
    // GASpecificConfig: 1024 samples a frame, no core coder, no extension
    put(0, 3);
    let bytes = len.div_ceil(8);
    (bits << (bytes * 8 - len)).to_be_bytes()[8 - bytes as usize..].to_vec()
}

/// For a config that names SBR outright (HE-AAC, HE-AAC v2), the config of
/// its AAC-LC core: the same stream as a decoder without SBR can play it
fn core_config(config: &[u8]) -> Option<Vec<u8>> {
    let mut bits = BitReaderLtr::new(config);
    let object_type = bits.read_bits_leq32(5).ok()?;
    if object_type != AOT_SBR && object_type != AOT_PS {
        return None;
    }
    // The first rate is the core's (the one after it is SBR's output rate)
    let rate = match bits.read_bits_leq32(4).ok()? {
        RATE_ESCAPE => bits.read_bits_leq32(24).ok()?,
        index => *AAC_SAMPLE_RATES.get(index as usize)?,
    };
    let channels = bits.read_bits_leq32(4).ok()?;
    // Skip SBR's rate: what follows is the core's own object type
    if bits.read_bits_leq32(4).ok()? == RATE_ESCAPE {
        bits.read_bits_leq32(24).ok()?;
    }
    (bits.read_bits_leq32(5).ok()? == AOT_AAC_LC).then(|| lc_config(rate, channels))
}

/// Symphonia's AAC-LC decoder, which also plays the AAC-LC core of a
/// track that declares HE-AAC (Symphonia alone turns such a track down)
pub(super) struct BuiltInAac(SymphoniaAac);

impl BuiltInAac {
    fn open(
        params: &AudioCodecParameters,
        opts: &AudioDecoderOptions,
    ) -> Result<Box<dyn AudioDecoder>> {
        let core = params.extra_data.as_deref().and_then(core_config);
        let decoder = match core {
            Some(core) => {
                let mut params = params.clone();
                params.with_extra_data(core.into_boxed_slice());
                SymphoniaAac::try_new(&params, opts)?
            }
            None => SymphoniaAac::try_new(params, opts)?,
        };
        Ok(Box::new(Self(decoder)))
    }
}

impl AudioDecoder for BuiltInAac {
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

impl RegisterableAudioDecoder for BuiltInAac {
    fn try_registry_new(
        params: &AudioCodecParameters,
        opts: &AudioDecoderOptions,
    ) -> Result<Box<dyn AudioDecoder>> {
        Self::open(params, opts)
    }

    fn supported_codecs() -> &'static [SupportedAudioCodec] {
        &[support_audio_codec!(
            CODEC_ID_AAC,
            "aac",
            "Advanced Audio Coding",
            &[codec_profile!(
                CODEC_PROFILE_AAC_LC,
                "aac-lc",
                "Low Complexity"
            )]
        )]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_labels_are_the_ones_the_ui_shows() {
        assert_eq!(
            AacDecoderKind::AudioToolbox.to_string(),
            "AudioToolbox (macOS)"
        );
        assert_eq!(
            AacDecoderKind::MediaFoundation.to_string(),
            "Media Foundation (Windows)"
        );
        assert_eq!(AacDecoderKind::FdkSystem.to_string(), "FDK (system)");
        assert_eq!(AacDecoderKind::BuiltIn.to_string(), "built-in AAC-LC");
        assert!(AacDecoderKind::AudioToolbox.decodes_he_aac());
        assert!(AacDecoderKind::MediaFoundation.decodes_he_aac());
        assert!(AacDecoderKind::FdkSystem.decodes_he_aac());
        assert!(!AacDecoderKind::BuiltIn.decodes_he_aac());
    }

    #[test]
    fn the_decoder_in_use_is_reported() {
        let kind = aac_decoder();
        assert_eq!(kind, aac_decoder(), "it stays the same");
        assert_eq!(fdk_version().is_some(), kind == AacDecoderKind::FdkSystem);
        assert_eq!(with_built_in_only(active), AacDecoderKind::BuiltIn);
        assert_eq!(active(), kind);
    }

    #[test]
    fn macos_plays_aac_with_audio_toolbox_and_nothing_else_does() {
        let on_macos = cfg!(target_os = "macos");
        assert_eq!(AacDecoderKind::AudioToolbox.available(), on_macos);
        assert_eq!(
            AacDecoderKind::choose(None) == AacDecoderKind::AudioToolbox,
            on_macos
        );
        // Asked for by name: only where it exists
        assert_eq!(
            AacDecoderKind::choose(Some(AacDecoderKind::AudioToolbox))
                == AacDecoderKind::AudioToolbox,
            on_macos
        );
    }

    #[test]
    fn windows_plays_aac_with_media_foundation_and_nothing_else_does() {
        let media_foundation = AacDecoderKind::MediaFoundation;
        if cfg!(windows) {
            // Wherever Windows has it (not on N without the Media Feature
            // Pack), it is the choice
            assert_eq!(
                AacDecoderKind::choose(None) == media_foundation,
                media_foundation.available()
            );
        } else {
            assert!(!media_foundation.available());
            assert_ne!(AacDecoderKind::choose(None), media_foundation);
            assert_ne!(
                AacDecoderKind::choose(Some(media_foundation)),
                media_foundation
            );
        }
    }

    /// The CI gate on Windows: a runner without Media Foundation prints
    /// the skip, which fails the "AAC decoders (Media Foundation)" step.
    /// The step also looks for the line printed at the end, so it fails
    /// if this test did not run at all.
    #[cfg(windows)]
    #[test]
    fn media_foundation_is_the_decoder_on_windows() {
        let kind = aac_decoder();
        if kind != AacDecoderKind::MediaFoundation {
            eprintln!("skipped: Media Foundation is not the AAC decoder here ({kind})");
            return;
        }
        assert!(AacDecoderKind::MediaFoundation.available());
        assert_eq!(fdk_version(), None, "FDK is not loaded for a log line");
        eprintln!("tested: the AAC decoder is {kind}");
    }

    #[test]
    fn a_decoder_can_be_asked_for_by_name() {
        let named = AacDecoderKind::from_name;
        assert_eq!(named("audiotoolbox"), Some(AacDecoderKind::AudioToolbox));
        assert_eq!(named("mf"), Some(AacDecoderKind::MediaFoundation));
        assert_eq!(
            named("MediaFoundation"),
            Some(AacDecoderKind::MediaFoundation)
        );
        assert_eq!(named("FDK"), Some(AacDecoderKind::FdkSystem));
        assert_eq!(named(" built-in "), Some(AacDecoderKind::BuiltIn));
        assert_eq!(named("builtin"), Some(AacDecoderKind::BuiltIn));
        assert_eq!(named("ffmpeg"), None);
        assert_eq!(named(""), None);
        // The built-in decoder is always there; one the system lacks gives
        // way to the usual choice
        assert_eq!(
            AacDecoderKind::choose(Some(AacDecoderKind::BuiltIn)),
            AacDecoderKind::BuiltIn
        );
        let usual = AacDecoderKind::choose(None);
        for kind in [
            AacDecoderKind::AudioToolbox,
            AacDecoderKind::MediaFoundation,
            AacDecoderKind::FdkSystem,
        ] {
            let chosen = AacDecoderKind::choose(Some(kind));
            assert_eq!(chosen, if kind.available() { kind } else { usual });
        }
    }

    #[test]
    fn the_argument_beats_the_variable() {
        use AacDecoderKind::*;
        assert_eq!(wanted(Some(BuiltIn), Some("fdk")), Some(BuiltIn));
        assert_eq!(wanted(Some(FdkSystem), None), Some(FdkSystem));
        assert_eq!(wanted(None, Some("fdk")), Some(FdkSystem));
        assert_eq!(wanted(None, None), None);
        // A bad variable warns and leaves the usual choice
        assert_eq!(wanted(None, Some("ffmpeg")), None);
    }

    #[test]
    fn every_name_is_taken() {
        for name in AacDecoderKind::NAMES.into_iter().chain(["mf", "builtin"]) {
            assert!(AacDecoderKind::from_name(name).is_some(), "{name}");
        }
    }

    #[cfg(not(feature = "system-fdk"))]
    #[test]
    fn without_the_feature_there_is_no_fdk() {
        assert!(!AacDecoderKind::FdkSystem.available());
        assert_ne!(aac_decoder(), AacDecoderKind::FdkSystem);
        #[cfg(not(any(target_os = "macos", windows)))]
        assert_eq!(aac_decoder(), AacDecoderKind::BuiltIn);
        // Windows: its own decoder, or the built-in one on N editions
        #[cfg(windows)]
        assert!(matches!(
            aac_decoder(),
            AacDecoderKind::MediaFoundation | AacDecoderKind::BuiltIn
        ));
        assert_eq!(fdk_version(), None);
    }

    #[test]
    fn an_lc_config_is_written_as_mp4_has_it() {
        // AAC-LC, 44.1 kHz, stereo: the usual two bytes
        assert_eq!(lc_config(44_100, 2), [0x12, 0x10]);
        assert_eq!(lc_config(22_050, 1), [0x13, 0x88]);
        // A rate outside the table is written out in 24 bits
        let odd = lc_config(12_345, 2);
        assert_eq!(odd.len(), 5);
        let mut bits = BitReaderLtr::new(&odd);
        assert_eq!(bits.read_bits_leq32(5).unwrap(), AOT_AAC_LC);
        assert_eq!(bits.read_bits_leq32(4).unwrap(), RATE_ESCAPE);
        assert_eq!(bits.read_bits_leq32(24).unwrap(), 12_345);
        assert_eq!(bits.read_bits_leq32(4).unwrap(), 2);
    }

    /// A config that names SBR (5) or PS (29) outright, over an AAC-LC
    /// core at 22.05 kHz that plays at 44.1 kHz
    fn explicit_config(object_type: u64, channels: u64) -> Vec<u8> {
        let bits: u64 = (object_type << 19) | (7 << 15) | (channels << 11) | (4 << 7) | (2 << 2);
        bits.to_be_bytes()[5..].to_vec()
    }

    #[test]
    fn a_config_that_names_sbr_gives_its_core() {
        assert_eq!(core_config(&explicit_config(5, 2)), Some(vec![0x13, 0x90]));
        // HE-AAC v2: the core is mono
        assert_eq!(core_config(&explicit_config(29, 1)), Some(vec![0x13, 0x88]));
        // Plain AAC-LC is left as it is, and so is a config cut short
        assert_eq!(core_config(&[0x12, 0x10]), None);
        assert_eq!(core_config(&explicit_config(5, 2)[..2]), None);
        assert_eq!(core_config(&[]), None);
    }

    #[test]
    fn the_decoder_that_plays_says_whether_it_decodes_sbr() {
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_ID_AAC)
            .with_sample_rate(44_100)
            .with_extra_data(explicit_config(5, 2).into_boxed_slice());
        let built_in = BuiltInAac::open(&params, &AudioDecoderOptions::default()).unwrap();
        assert!(!decodes_sbr(built_in.as_ref()));
    }

    #[test]
    fn the_built_in_decoder_takes_a_track_that_declares_he_aac() {
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_ID_AAC)
            .with_sample_rate(44_100)
            .with_extra_data(explicit_config(5, 2).into_boxed_slice());
        let opts = AudioDecoderOptions::default();
        assert!(
            SymphoniaAac::try_new(&params, &opts).is_err(),
            "Symphonia alone takes it now: the core config is no longer needed"
        );
        let decoder = BuiltInAac::open(&params, &opts).unwrap();
        // It plays the core: 22.05 kHz
        assert_eq!(decoder.codec_params().sample_rate, Some(22_050));
    }
}
