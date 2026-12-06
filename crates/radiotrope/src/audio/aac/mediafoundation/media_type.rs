//! The media types the decoder is set up with: AAC in, float PCM out

use windows::core::GUID;
use windows::Win32::Media::MediaFoundation::{
    IMFMediaType, IMFTransform, MFAudioFormat_AAC, MFAudioFormat_Float, MFMediaType_Audio,
    MF_E_NO_MORE_TYPES, MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_USER_DATA,
};

use super::sys::Mf;

/// `MF_MT_AAC_PAYLOAD_TYPE` 0: raw access units, one a sample, the way
/// the demuxers hand them over (with the ADTS headers taken off)
pub(super) const PAYLOAD_RAW: u16 = 0;

/// What the decoder puts out
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Format {
    pub rate: u32,
    pub channels: u32,
}

impl Format {
    /// Whether it is a format the engine is handed: a rate, on one or two
    /// channels
    pub(super) fn plays(&self) -> bool {
        self.rate > 0 && (1..=2).contains(&self.channels)
    }
}

/// `MF_MT_USER_DATA` for AAC: the part of `HEAACWAVEINFO` after its
/// `WAVEFORMATEX` (12 bytes, little-endian), then the AudioSpecificConfig
pub(super) fn user_data(payload: u16, profile_level: u16, config: &[u8]) -> Vec<u8> {
    let mut data = Vec::with_capacity(12 + config.len());
    data.extend_from_slice(&payload.to_le_bytes()); // wPayloadType
    data.extend_from_slice(&profile_level.to_le_bytes()); // wAudioProfileLevelIndication
    data.extend_from_slice(&0u16.to_le_bytes()); // wStructType 0: a config follows
    data.extend_from_slice(&0u16.to_le_bytes()); // wReserved1
    data.extend_from_slice(&0u32.to_le_bytes()); // dwReserved2
    data.extend_from_slice(config);
    data
}

/// The input type for raw AAC whose core plays at `rate` on `channels`,
/// with the AudioSpecificConfig `config`
pub(super) fn input_type(
    mf: &Mf,
    rate: u32,
    channels: u32,
    config: &[u8],
) -> windows::core::Result<IMFMediaType> {
    let media_type = mf.media_type()?;
    // SAFETY: plain attribute calls on a type of our own
    unsafe {
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
        media_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
        media_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
        // The output wanted: 32-bit float
        media_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32)?;
        media_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, u32::from(PAYLOAD_RAW))?;
        // (The profile and level: 0, unknown)
        media_type.SetBlob(&MF_MT_USER_DATA, &user_data(PAYLOAD_RAW, 0, config))?;
    }
    Ok(media_type)
}

/// The format of an output type, if it is float PCM
pub(super) fn float_format(media_type: &IMFMediaType) -> Option<Format> {
    // SAFETY: plain attribute calls
    unsafe {
        let subtype: GUID = media_type.GetGUID(&MF_MT_SUBTYPE).ok()?;
        if subtype != MFAudioFormat_Float {
            return None;
        }
        Some(Format {
            rate: media_type.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).ok()?,
            channels: media_type.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).ok()?,
        })
    }
}

/// Every output type the decoder offers now, with its format if it is
/// float PCM
pub(super) fn offered(mft: &IMFTransform) -> Vec<(IMFMediaType, Option<Format>)> {
    let mut types = Vec::new();
    for index in 0.. {
        // SAFETY: a plain call; it fails past the last type
        match unsafe { mft.GetOutputAvailableType(0, index) } {
            Ok(media_type) => {
                let format = float_format(&media_type);
                types.push((media_type, format));
            }
            Err(error) => {
                if error.code() != MF_E_NO_MORE_TYPES {
                    log::debug!("GetOutputAvailableType: {error}");
                }
                break;
            }
        }
    }
    types
}

/// The output type to set: the first float type the decoder offers, on
/// one or two channels. The offered type is taken as it is, not built by
/// hand: the decoder turns down a type that lacks an attribute it wants.
pub(super) fn pick_output(mft: &IMFTransform) -> Option<(IMFMediaType, Format)> {
    offered(mft).into_iter().find_map(|(media_type, format)| {
        format
            .filter(Format::plays)
            .map(|format| (media_type, format))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_user_data_is_laid_out_as_microsoft_shows_it() {
        // The example of Microsoft's "AAC Decoder" page: raw AAC, profile
        // and level 0x2A, 48 kHz 5.1 (the config 0x11B0)
        assert_eq!(
            user_data(PAYLOAD_RAW, 0x2A, &[0x11, 0xB0]),
            [0x00, 0x00, 0x2A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x11, 0xB0]
        );
        // Raw is payload type 0
        assert_eq!(user_data(PAYLOAD_RAW, 0, &[])[..2], [0, 0]);
        assert_eq!(user_data(1, 0, &[0x12, 0x10]).len(), 14);
    }
}
