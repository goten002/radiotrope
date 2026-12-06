//! Windows' AAC decoder (the "Microsoft AAC Audio Decoder MFT"), fed one
//! access unit at a time

use std::mem::ManuallyDrop;

use windows::Win32::Foundation::E_UNEXPECTED;
use windows::Win32::Media::MediaFoundation::{
    CMSAACDecMFT, IMFMediaType, IMFSample, IMFTransform, MFSampleExtension_Discontinuity,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoGetApartmentType, APTTYPE, APTTYPEQUALIFIER, APTTYPE_MAINSTA, APTTYPE_STA,
    CLSCTX_INPROC_SERVER,
};

use super::media_type::{self, Format};
use super::sys::Mf;

/// Output types changed in a row before the decoder counts as broken
/// (Firefox stops at 100 too)
const MAX_TYPE_CHANGES: u32 = 100;

/// Output samples taken for one input before the decoder counts as
/// broken: it gives one, and a few after a change of its output
const MAX_OUTPUTS: u32 = 64;

/// The most bytes one output sample can hold: 2048 frames (with SBR) on
/// up to 8 channels of 32-bit float, twice over
const OUTPUT_BYTES: u32 = 2 * 2048 * 8 * 4;

/// 100-nanosecond units a second: Media Foundation's clock
const UNITS: i64 = 10_000_000;

/// What went wrong, for the log
pub(crate) type Error = String;

/// Windows' AAC decoder, set up for one stream
pub(crate) struct Transform {
    mf: &'static Mf,
    mft: IMFTransform,
    /// The sample to decode into, unless the decoder hands out its own
    output: Option<IMFSample>,
    /// What it puts out now
    format: Format,
    /// The time of the next input sample, and the length of one
    time: i64,
    duration: i64,
    /// The next input sample follows a jump in the stream
    discontinuity: bool,
}

// SAFETY: Media Foundation's objects are free-threaded: they live in the
// MTA, which the program keeps up (`Mf::start`), and "must be thread-safe"
// (Microsoft, "Media Foundation and COM"). The decoder is used by one
// thread at a time (`&mut self`), and may move from the thread that made
// it to the one that decodes. `new` turns down a thread in an STA.
unsafe impl Send for Transform {}
// SAFETY: as above. Only `&mut self` methods reach the decoder (`format`
// reads a field), and the decoder is thread-safe by itself.
unsafe impl Sync for Transform {}

impl Transform {
    /// A decoder for raw AAC whose core plays at `rate` on `channels`,
    /// set up with the AudioSpecificConfig `config`
    pub(crate) fn new(
        mf: &'static Mf,
        rate: u32,
        channels: u32,
        config: &[u8],
    ) -> Result<Self, Error> {
        if let Some(apartment) = single_threaded_apartment() {
            return Err(format!(
                "this thread is in a single-threaded apartment ({apartment})"
            ));
        }
        // SAFETY: COM calls with valid arguments. By CLSID: Microsoft's own
        // decoder, never a codec pack's
        let mft: IMFTransform =
            unsafe { CoCreateInstance(&CMSAACDecMFT, None, CLSCTX_INPROC_SERVER) }
                .map_err(|error| format!("no AAC decoder in Windows: {error}"))?;
        let input = media_type::input_type(mf, rate, channels, config)
            .map_err(|error| format!("input type: {error}"))?;
        // SAFETY: as above
        unsafe { mft.SetInputType(0, &input, 0) }.map_err(|error| {
            format!("the decoder turns down {rate} Hz on {channels} ch: {error}")
        })?;
        let format = set_output(&mft)?;
        // SAFETY: as above
        let info = unsafe { mft.GetOutputStreamInfo(0) }
            .map_err(|error| format!("GetOutputStreamInfo: {error}"))?;
        let provides_samples = info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                as u32
            == MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32;
        let output = if provides_samples {
            None
        } else {
            let sample = mf
                .sample()
                .map_err(|error| format!("MFCreateSample: {error}"))?;
            let buffer = mf
                .memory_buffer(OUTPUT_BYTES.max(info.cbSize))
                .map_err(|error| format!("MFCreateMemoryBuffer: {error}"))?;
            // SAFETY: as above
            unsafe { sample.AddBuffer(&buffer) }.map_err(|error| format!("AddBuffer: {error}"))?;
            Some(sample)
        };
        // SAFETY: as above
        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .and_then(|()| mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0))
        }
        .map_err(|error| format!("ProcessMessage: {error}"))?;
        Ok(Self {
            mf,
            mft,
            output,
            format,
            time: 0,
            duration: 1024 * UNITS / i64::from(rate),
            discontinuity: false,
        })
    }

    /// What the decoder puts out now
    pub(crate) fn format(&self) -> Format {
        self.format
    }

    /// Hands the decoder one access unit
    pub(crate) fn push(&mut self, data: &[u8]) -> Result<(), Error> {
        if data.is_empty() {
            return Err("an empty access unit".to_string());
        }
        let sample = self
            .input_sample(data)
            .map_err(|error| format!("input sample: {error}"))?;
        // SAFETY: a COM call with a valid sample
        match unsafe { self.mft.ProcessInput(0, &sample, 0) } {
            Ok(()) => Ok(()),
            // Output it has not handed out yet: `pull` takes it, every
            // call, so this is not expected
            Err(error) if error.code() == MF_E_NOTACCEPTING => {
                Err("the decoder takes no input before its output is taken".to_string())
            }
            Err(error) => Err(format!("ProcessInput: {error}")),
        }
    }

    fn input_sample(&mut self, data: &[u8]) -> windows::core::Result<IMFSample> {
        let buffer = self.mf.memory_buffer(data.len() as u32)?;
        // SAFETY: the buffer holds at least `data.len()` bytes (its
        // `capacity`), locked while they are copied in
        unsafe {
            let mut at = std::ptr::null_mut();
            let mut capacity = 0;
            buffer.Lock(&mut at, Some(&mut capacity), None)?;
            let fits = !at.is_null() && capacity as usize >= data.len();
            if fits {
                std::ptr::copy_nonoverlapping(data.as_ptr(), at, data.len());
            }
            buffer.Unlock()?;
            if !fits {
                return Err(E_UNEXPECTED.into());
            }
            buffer.SetCurrentLength(data.len() as u32)?;
        }
        let sample = self.mf.sample()?;
        // SAFETY: plain calls on a sample of our own
        unsafe {
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.time)?;
            sample.SetSampleDuration(self.duration)?;
            if std::mem::take(&mut self.discontinuity) {
                sample.SetUINT32(&MFSampleExtension_Discontinuity, 1)?;
            }
        }
        self.time += self.duration;
        Ok(sample)
    }

    /// Takes all the audio the decoder has ready, and hands each output
    /// sample to `each`, interleaved, with its format. The format is read
    /// from the decoder for every sample: its rate can change without a
    /// word (Firefox has seen it).
    pub(crate) fn pull(&mut self, mut each: impl FnMut(Format, &[f32])) -> Result<(), Error> {
        let mut changes = 0;
        // (Bounded: a decoder that never asks for more input must not hold
        // the decode thread for good)
        for _ in 0..MAX_OUTPUTS + MAX_TYPE_CHANGES {
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(self.output.clone()),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0;
            if let Some(output) = &self.output {
                // SAFETY: a plain call on our own buffer
                if let Ok(buffer) = unsafe { output.GetBufferByIndex(0) } {
                    let _ = unsafe { buffer.SetCurrentLength(0) };
                }
            }
            // SAFETY: one output buffer, for stream 0
            let result = unsafe { self.mft.ProcessOutput(0, &mut buffers, &mut status) };
            let [buffer] = buffers;
            let sample = ManuallyDrop::into_inner(buffer.pSample);
            drop(ManuallyDrop::into_inner(buffer.pEvents));
            match result {
                Ok(()) => {
                    changes = 0;
                    let Some(sample) = sample else {
                        continue;
                    };
                    self.format = self.current_format()?;
                    let pcm =
                        read_float(&sample).map_err(|error| format!("output sample: {error}"))?;
                    each(self.format, &pcm);
                }
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    changes += 1;
                    if changes > MAX_TYPE_CHANGES {
                        return Err("the decoder keeps changing its output".to_string());
                    }
                    self.format = set_output(&self.mft)?;
                }
                Err(error) => return Err(format!("ProcessOutput: {error}")),
            }
        }
        Err("the decoder keeps putting out audio for one input".to_string())
    }

    /// The format of the output type set now: float on one or two
    /// channels, as `pick_output` asked for. Anything else is an error:
    /// the samples could not be laid out.
    fn current_format(&mut self) -> Result<Format, Error> {
        // SAFETY: a plain call
        let current = unsafe { self.mft.GetOutputCurrentType(0) }
            .map_err(|error| format!("GetOutputCurrentType: {error}"))?;
        media_type::float_format(&current)
            .filter(Format::plays)
            .ok_or_else(|| "the output is not float on 1 or 2 channels".to_string())
    }

    /// Drops what the decoder holds: a jump in the stream, or an error.
    /// The media types stay.
    pub(crate) fn flush(&mut self) {
        // SAFETY: a plain call
        if let Err(error) = unsafe { self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) } {
            log::debug!("AAC: Media Foundation's flush: {error}");
        }
        self.discontinuity = true;
    }
}

/// Sets the output type the decoder offers (see `pick_output`)
fn set_output(mft: &IMFTransform) -> Result<Format, Error> {
    let (output, format): (IMFMediaType, Format) = media_type::pick_output(mft)
        .ok_or("the decoder offers no float output on 1 or 2 channels")?;
    // SAFETY: a COM call with a type the decoder offered
    unsafe { mft.SetOutputType(0, &output, 0) }
        .map_err(|error| format!("SetOutputType: {error}"))?;
    Ok(format)
}

/// The float samples in `sample`
fn read_float(sample: &IMFSample) -> windows::core::Result<Vec<f32>> {
    // SAFETY: the buffer is locked while its `length` bytes are read
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut at = std::ptr::null_mut();
        let mut length = 0;
        buffer.Lock(&mut at, None, Some(&mut length))?;
        // (An empty buffer may come with no address: not a slice)
        let pcm = if at.is_null() || length == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(at, length as usize)
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&b| f32::from_ne_bytes(b))
                .collect()
        };
        buffer.Unlock()?;
        Ok(pcm)
    }
}

/// The kind of single-threaded apartment this thread is in, if it is in
/// one. The decoder is not made there: it couldn't move to another thread.
fn single_threaded_apartment() -> Option<&'static str> {
    let mut kind = APTTYPE::default();
    let mut qualifier = APTTYPEQUALIFIER::default();
    // SAFETY: a plain call; it fails on a thread with no apartment, which
    // is fine (the implicit MTA)
    unsafe { CoGetApartmentType(&mut kind, &mut qualifier) }.ok()?;
    match kind {
        APTTYPE_STA => Some("STA"),
        APTTYPE_MAINSTA => Some("main STA"),
        _ => None,
    }
}
