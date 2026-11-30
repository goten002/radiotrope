//! The last step before the device, run in the audio callback: the volume,
//! the fade-out when another station starts, and dither for devices that
//! take 16-bit samples. Lock-free and allocation-free, as the audio thread
//! must be.
//!
//! A station that is leaving (stopped, or replaced by the next one) keeps
//! the volume it had then ([`Leaving`]): the volume set afterwards is for
//! the next station. The Sleep Timer and a fading scheduled Stop turn the
//! volume down, stop the station and put the volume back at once, and what
//! is still to play of the stopped station must not be heard at that.

use std::num::NonZero;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rodio::Source;

use crate::config::sound::FADE_OUT_MS;

/// How long a volume change takes to glide in, so a dragged slider
/// doesn't crackle
const VOLUME_GLIDE_SECS: f32 = 0.01;
/// One step of a 16-bit sample
const LSB_16: f32 = 1.0 / 32_768.0;

/// The volume every station's output plays at, as set by the engine
#[derive(Debug)]
pub(crate) struct SharedVolume(AtomicU32);

impl SharedVolume {
    pub(crate) fn new(gain: f32) -> Arc<Self> {
        Arc::new(Self(AtomicU32::new(gain.to_bits())))
    }

    /// Linear gain. Release: whoever sees it also sees the hold of a
    /// station that left before it was set (see [`target`]).
    pub(crate) fn set(&self, gain: f32) {
        self.0.store(gain.to_bits(), Ordering::Release);
    }

    pub(crate) fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Acquire))
    }
}

/// No volume is held: not one a volume can be
const NOT_HELD: u32 = f32::NAN.to_bits();

/// How a station leaves, told by the engine to the station's outputs
#[derive(Debug)]
pub(crate) struct Leaving {
    /// The gain it keeps from then on, or `NOT_HELD`
    held: AtomicU32,
    /// It fades out and ends
    fade: AtomicBool,
}

impl Leaving {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            held: AtomicU32::new(NOT_HELD),
            fade: AtomicBool::new(false),
        })
    }

    /// The station was stopped: what is left of it plays at `gain` (the
    /// volume now), whatever the volume is set to afterwards
    pub(crate) fn hold(&self, gain: f32) {
        self.held.store(gain.to_bits(), Ordering::SeqCst);
    }

    /// The station fades out from `gain` (the volume now) and ends
    pub(crate) fn fade_out(&self, gain: f32) {
        // The gain first: an output that sees the fade has it
        self.hold(gain);
        self.fade.store(true, Ordering::SeqCst);
    }

    fn held(&self) -> Option<f32> {
        let gain = f32::from_bits(self.held.load(Ordering::Acquire));
        (!gain.is_nan()).then_some(gain)
    }
}

/// A `Source` adapter for a station's audio on its way to the device
pub(crate) struct OutputStage<S> {
    inner: S,
    volume: Arc<SharedVolume>,
    gain: f32,
    glide: f32,
    rate: u32,
    /// Says when the station should keep its volume, fade out and end
    leaving: Arc<Leaving>,
    /// Samples of the fade left, and in all, once it started
    fade_left: usize,
    fade_total: usize,
    dither: bool,
    rng: u32,
}

impl<S> OutputStage<S>
where
    S: Source<Item = f32>,
{
    /// `dither` for a device that takes 16-bit samples
    pub(crate) fn new(
        inner: S,
        volume: Arc<SharedVolume>,
        leaving: Arc<Leaving>,
        dither: bool,
    ) -> Self {
        let rate = inner.sample_rate().get();
        Self {
            gain: target(&volume, &leaving),
            inner,
            volume,
            glide: glide(rate),
            rate,
            leaving,
            fade_left: 0,
            fade_total: 0,
            dither,
            rng: 0x9E37_79B9,
        }
    }

    /// Uniform in 0..1 (xorshift: cheap, and plenty for dither)
    fn random(&mut self) -> f32 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng = x;
        (x >> 8) as f32 / (1u32 << 24) as f32
    }
}

/// The gain a station plays at: the volume, or the one it held when it
/// left, which the volume set after it left doesn't touch.
///
/// The volume is read first. The engine holds a leaving station's volume
/// before it sets the next one, so a volume read before the hold is the
/// old one, and one read after it was set comes with the hold. Read the
/// other way round, the audio thread could find no hold, and then the
/// volume set just after it: the stopped station heard, for a sample or
/// two, gliding up to the volume put back for the next one.
fn target(volume: &SharedVolume, leaving: &Leaving) -> f32 {
    target_with(volume, leaving, || {})
}

/// [`target`], with `between` run between its two reads: the tests put the
/// engine's steps there. Nothing is left of it in `target`.
#[inline(always)]
fn target_with(volume: &SharedVolume, leaving: &Leaving, between: impl FnOnce()) -> f32 {
    let volume = volume.get();
    between();
    leaving.held().unwrap_or(volume)
}

fn glide(rate: u32) -> f32 {
    1.0 - (-1.0 / (VOLUME_GLIDE_SECS * rate.max(1) as f32)).exp()
}

impl<S> Iterator for OutputStage<S>
where
    S: Source<Item = f32>,
{
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.fade_total == 0 && self.leaving.fade.load(Ordering::Relaxed) {
            let frames = (u64::from(self.rate) * FADE_OUT_MS / 1000).max(1) as usize;
            self.fade_total = frames * usize::from(self.inner.channels().get());
            self.fade_left = self.fade_total;
        }
        let fade = if self.fade_total > 0 {
            if self.fade_left == 0 {
                return None;
            }
            self.fade_left -= 1;
            // Smoothstep down: no corner at either end
            let t = self.fade_left as f32 / self.fade_total as f32;
            t * t * (3.0 - 2.0 * t)
        } else {
            1.0
        };

        let x = self.inner.next()?;
        let rate = self.inner.sample_rate().get();
        if rate != self.rate {
            self.rate = rate;
            self.glide = glide(rate);
        }
        let target = target(&self.volume, &self.leaving);
        self.gain += (target - self.gain) * self.glide;
        if (target - self.gain).abs() < 1e-5 {
            self.gain = target;
        }
        let mut y = x * self.gain * fade;
        if self.dither && y != 0.0 {
            // Triangular dither of one step: the rounding to 16 bits
            // becomes a steady hiss far down instead of distortion that
            // follows the music. Exact silence stays silent.
            y += (self.random() - self.random()) * LSB_16;
        }
        Some(y)
    }
}

impl<S> Source for OutputStage<S>
where
    S: Source<Item = f32>,
{
    fn current_span_len(&self) -> Option<usize> {
        self.inner.current_span_len()
    }

    fn channels(&self) -> NonZero<u16> {
        self.inner.channels()
    }

    fn sample_rate(&self) -> NonZero<u32> {
        self.inner.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::buffer::SamplesBuffer;

    fn stage(samples: Vec<f32>, volume: f32, dither: bool) -> OutputStage<SamplesBuffer> {
        OutputStage::new(
            SamplesBuffer::new(
                NonZero::new(2).unwrap(),
                NonZero::new(48_000).unwrap(),
                samples,
            ),
            SharedVolume::new(volume),
            Leaving::new(),
            dither,
        )
    }

    #[test]
    fn plays_at_the_volume() {
        let out: Vec<f32> = stage(vec![0.5; 1_000], 0.25, false).collect();
        assert!(out.iter().all(|&x| x == 0.125));
    }

    #[test]
    fn a_volume_change_glides() {
        let mut s = stage(vec![0.5; 96_000], 1.0, false);
        for _ in 0..1_000 {
            s.next();
        }
        s.volume.set(0.0);
        let x = s.next().unwrap();
        assert!(x > 0.45, "jumped: {x}");
        let rest: Vec<f32> = s.collect();
        assert_eq!(*rest.last().unwrap(), 0.0);
    }

    #[test]
    fn fades_out_and_ends() {
        let mut s = stage(vec![0.5; 96_000 * 2], 1.0, false);
        for _ in 0..1_000 {
            s.next();
        }
        s.leaving.fade_out(1.0);
        let rest: Vec<f32> = s.collect();
        let fade = (48_000 * FADE_OUT_MS / 1000) as usize * 2;
        assert_eq!(rest.len(), fade);
        assert!(rest[0] > 0.49);
        assert!(rest[fade / 2] > 0.2 && rest[fade / 2] < 0.3);
        assert!(*rest.last().unwrap() < 0.001);
        // Gently: no step bigger than a smooth fade takes
        assert!(rest.windows(2).all(|w| (w[0] - w[1]).abs() < 0.001));
    }

    #[test]
    fn a_fading_station_keeps_its_volume_when_the_volume_is_put_back() {
        // The end of a Sleep Timer's fade: nearly silent, then stopped,
        // and the volume back at the user's for the next station
        let mut s = stage(vec![0.5; 96_000 * 2], 0.01, false);
        for _ in 0..1_000 {
            s.next();
        }
        s.leaving.fade_out(s.volume.get());
        s.volume.set(1.0);
        let rest: Vec<f32> = s.collect();
        assert_eq!(rest.len(), (48_000 * FADE_OUT_MS / 1000) as usize * 2);
        let loudest = rest.iter().fold(0.0f32, |a, &x| a.max(x.abs()));
        assert!(loudest <= 0.005, "heard at the volume put back: {loudest}");
    }

    #[test]
    fn a_stopped_station_keeps_its_volume_until_its_player_ends_it() {
        let mut s = stage(vec![0.5; 96_000], 0.01, false);
        for _ in 0..1_000 {
            s.next();
        }
        s.leaving.hold(s.volume.get());
        s.volume.set(1.0);
        // Not faded, so it plays on until the player drops it
        let rest: Vec<f32> = s.collect();
        assert_eq!(rest.len(), 96_000 - 1_000);
        assert!(rest.iter().all(|&x| x == 0.005));
    }

    /// The end of a fade to a stop, as the engine runs it: the station
    /// keeps the volume it has, then the volume is put back
    fn stop_and_put_back(volume: &SharedVolume, leaving: &Leaving) {
        leaving.hold(volume.get());
        volume.set(1.0);
    }

    #[test]
    fn the_volume_put_back_is_never_the_stopped_stations_wherever_the_stop_falls() {
        // The audio thread reads twice; the engine's two steps can fall
        // before, between and after those reads in six ways. In each, the
        // station plays at the fade's 0.01, never at the 1.0 put back.
        // Read the other way round (the hold first), the steps both falling
        // between the reads gave 1.0: the blip at the end of a fade.
        for (hold_at, set_at) in [(0, 0), (0, 1), (0, 2), (1, 1), (1, 2), (2, 2)] {
            let volume = SharedVolume::new(0.01);
            let leaving = Leaving::new();
            let step = |at: u8| {
                if hold_at == at {
                    leaving.hold(volume.get());
                }
                if set_at == at {
                    volume.set(1.0);
                }
            };
            step(0);
            let heard = target_with(&volume, &leaving, || step(1));
            step(2);
            assert_eq!(heard, 0.01, "hold at {hold_at}, volume back at {set_at}");
            assert_eq!(target(&volume, &leaving), 0.01);
        }
    }

    #[test]
    fn the_volume_put_back_is_never_the_stopped_stations_on_two_threads() {
        // The same on two threads at full speed, many times over: one
        // reads as the audio thread does, the other stops the station and
        // puts the volume back. On a CPU that may reorder the two writes or
        // the two reads (ARM), this is what the Release and Acquire on the
        // volume are for. It can't fail by chance: only if the order is
        // wrong.
        use std::sync::atomic::AtomicUsize;
        use std::thread;
        use std::time::Instant;

        // As many rounds as fit in the time, on a busy machine fewer
        const ROUNDS: usize = 20_000;
        const TIME: Duration = Duration::from_secs(2);
        let rounds: Arc<Vec<_>> = Arc::new(
            (0..ROUNDS)
                .map(|_| (SharedVolume::new(0.01), Leaving::new()))
                .collect(),
        );
        // The round the reader is on (from 1), and whether to go on
        let at = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicBool::new(false));
        let reader = {
            let (rounds, at, done) = (rounds.clone(), at.clone(), done.clone());
            thread::spawn(move || {
                let mut wrong = None;
                for (round, (volume, leaving)) in rounds.iter().enumerate() {
                    if done.load(Ordering::SeqCst) {
                        break;
                    }
                    at.store(round + 1, Ordering::SeqCst);
                    // Until the hold is seen, and then past the volume
                    // being put back
                    let (mut reads, mut after_hold) = (0u32, 0);
                    while after_hold < 32 {
                        let heard = target(volume, leaving);
                        if heard != 0.01 {
                            wrong.get_or_insert((round, heard));
                        }
                        if after_hold > 0 || leaving.held().is_some() {
                            after_hold += 1;
                        }
                        // One CPU for both threads: let the other one run
                        reads += 1;
                        if reads.is_multiple_of(4096) {
                            thread::yield_now();
                        }
                    }
                }
                wrong
            })
        };
        let started = Instant::now();
        for (round, (volume, leaving)) in rounds.iter().enumerate() {
            if started.elapsed() >= TIME {
                // The reader may be on this round already: end it
                done.store(true, Ordering::SeqCst);
                stop_and_put_back(volume, leaving);
                break;
            }
            // Once the reader is reading this round
            while at.load(Ordering::SeqCst) <= round {
                thread::yield_now();
            }
            stop_and_put_back(volume, leaving);
        }
        let wrong = reader.join().unwrap();
        assert_eq!(wrong, None, "(round, gain) heard at the volume put back");
    }

    #[test]
    fn dither_is_one_step_and_keeps_silence() {
        let out: Vec<f32> = stage(vec![0.5; 20_000], 1.0, true).collect();
        assert!(out.iter().all(|&x| (x - 0.5).abs() <= LSB_16));
        let spread = out.iter().filter(|&&x| x != 0.5).count();
        assert!(spread > 19_000, "no dither: {spread}");
        let mean = out.iter().map(|&x| x - 0.5).sum::<f32>() / out.len() as f32;
        assert!(mean.abs() < LSB_16 * 0.05, "{mean}");
        let silent: Vec<f32> = stage(vec![0.0; 1_000], 1.0, true).collect();
        assert!(silent.iter().all(|&x| x == 0.0));
    }
}
