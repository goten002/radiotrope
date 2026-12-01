//! Settings for the filters: the Volume Leveler (station volume matching),
//! the Hiss Reducer's and the Crackle Filter's strengths and the switches
//! of the Hum Filter, the Rumble Filter and Smooth Switching. What the leveler is doing to the
//! station playing now is read back through [`LevelReadout`], and the hum
//! the Hum Filter removes through [`HumReadout`].

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use crate::config::sound::*;

/// How loud matched stations play
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum LevelTarget {
    Quiet,
    #[default]
    Normal,
    Loud,
}

impl LevelTarget {
    /// The loudness stations are brought to, in LUFS
    pub fn lufs(self) -> f32 {
        match self {
            LevelTarget::Quiet => TARGET_QUIET_LUFS,
            LevelTarget::Normal => TARGET_NORMAL_LUFS,
            LevelTarget::Loud => TARGET_LOUD_LUFS,
        }
    }

    /// "quiet", "normal" or "loud", as settings and the Remote API name it
    pub fn as_str(self) -> &'static str {
        match self {
            LevelTarget::Quiet => "quiet",
            LevelTarget::Normal => "normal",
            LevelTarget::Loud => "loud",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "quiet" => Some(LevelTarget::Quiet),
            "normal" => Some(LevelTarget::Normal),
            "loud" => Some(LevelTarget::Loud),
            _ => None,
        }
    }
}

/// How hard the Hiss Reducer works
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HissLevel {
    #[default]
    Off,
    Light,
    Strong,
}

impl HissLevel {
    /// "off", "light" or "strong", as settings and the Remote API name it
    pub fn as_str(self) -> &'static str {
        match self {
            HissLevel::Off => "off",
            HissLevel::Light => "light",
            HissLevel::Strong => "strong",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(HissLevel::Off),
            "light" => Some(HissLevel::Light),
            "strong" => Some(HissLevel::Strong),
            _ => None,
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            HissLevel::Off => 0,
            HissLevel::Light => 1,
            HissLevel::Strong => 2,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => HissLevel::Light,
            2 => HissLevel::Strong,
            _ => HissLevel::Off,
        }
    }
}

/// How hard the Crackle Filter works
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CrackleLevel {
    #[default]
    Off,
    Light,
    Strong,
}

impl CrackleLevel {
    /// "off", "light" or "strong", as settings and the Remote API name it
    pub fn as_str(self) -> &'static str {
        match self {
            CrackleLevel::Off => "off",
            CrackleLevel::Light => "light",
            CrackleLevel::Strong => "strong",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(CrackleLevel::Off),
            "light" => Some(CrackleLevel::Light),
            "strong" => Some(CrackleLevel::Strong),
            _ => None,
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            CrackleLevel::Off => 0,
            CrackleLevel::Light => 1,
            CrackleLevel::Strong => 2,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => CrackleLevel::Light,
            2 => CrackleLevel::Strong,
            _ => CrackleLevel::Off,
        }
    }
}

/// The filters' on/off switches, read without the lock by the sources and
/// the engine
#[derive(Debug)]
pub struct FilterSwitches {
    hiss: AtomicU8,
    crackle: AtomicU8,
    hum_filter: AtomicBool,
    rumble_filter: AtomicBool,
    smooth_switching: AtomicBool,
}

impl FilterSwitches {
    pub fn hiss(&self) -> HissLevel {
        HissLevel::from_u8(self.hiss.load(Ordering::Relaxed))
    }

    pub fn crackle(&self) -> CrackleLevel {
        CrackleLevel::from_u8(self.crackle.load(Ordering::Relaxed))
    }

    pub fn hum_filter(&self) -> bool {
        self.hum_filter.load(Ordering::Relaxed)
    }

    pub fn rumble_filter(&self) -> bool {
        self.rumble_filter.load(Ordering::Relaxed)
    }

    pub fn smooth_switching(&self) -> bool {
        self.smooth_switching.load(Ordering::Relaxed)
    }
}

impl Default for FilterSwitches {
    fn default() -> Self {
        Self {
            hiss: AtomicU8::new(0),
            crackle: AtomicU8::new(0),
            hum_filter: AtomicBool::new(true),
            rumble_filter: AtomicBool::new(true),
            smooth_switching: AtomicBool::new(true),
        }
    }
}

/// Thread-safe handle to the Sound settings
pub type SharedSoundParams = Arc<Mutex<SoundParams>>;

/// The Sound settings. Like the equalizer's, they change only through the
/// setters, which bump a counter the sources read without the lock.
#[derive(Debug)]
pub struct SoundParams {
    match_volume: bool,
    target: LevelTarget,
    hiss: HissLevel,
    crackle: CrackleLevel,
    hum_filter: bool,
    rumble_filter: bool,
    smooth_switching: bool,
    switches: Arc<FilterSwitches>,
    changes: Arc<AtomicU64>,
}

impl Default for SoundParams {
    fn default() -> Self {
        Self {
            match_volume: true,
            target: LevelTarget::Normal,
            hiss: HissLevel::Off,
            crackle: CrackleLevel::Off,
            hum_filter: true,
            rumble_filter: true,
            smooth_switching: true,
            switches: Arc::new(FilterSwitches::default()),
            changes: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl SoundParams {
    pub fn new_shared() -> SharedSoundParams {
        Arc::new(Mutex::new(Self::default()))
    }

    pub fn match_volume(&self) -> bool {
        self.match_volume
    }

    pub fn target(&self) -> LevelTarget {
        self.target
    }

    pub fn hiss(&self) -> HissLevel {
        self.hiss
    }

    pub fn crackle(&self) -> CrackleLevel {
        self.crackle
    }

    pub fn hum_filter(&self) -> bool {
        self.hum_filter
    }

    pub fn rumble_filter(&self) -> bool {
        self.rumble_filter
    }

    pub fn smooth_switching(&self) -> bool {
        self.smooth_switching
    }

    /// The switches as the sources read them
    pub fn switches(&self) -> Arc<FilterSwitches> {
        self.switches.clone()
    }

    /// How many times the settings have changed
    pub fn generation(&self) -> u64 {
        self.changes.load(Ordering::Acquire)
    }

    pub(crate) fn changes(&self) -> Arc<AtomicU64> {
        self.changes.clone()
    }

    fn changed(&mut self) {
        self.changes.fetch_add(1, Ordering::Release);
    }

    pub fn set_match_volume(&mut self, on: bool) {
        self.match_volume = on;
        self.changed();
    }

    pub fn set_target(&mut self, target: LevelTarget) {
        self.target = target;
        self.changed();
    }

    pub fn set_hiss(&mut self, level: HissLevel) {
        self.hiss = level;
        self.switches.hiss.store(level.to_u8(), Ordering::Relaxed);
        self.changed();
    }

    pub fn set_crackle(&mut self, level: CrackleLevel) {
        self.crackle = level;
        self.switches
            .crackle
            .store(level.to_u8(), Ordering::Relaxed);
        self.changed();
    }

    pub fn set_hum_filter(&mut self, on: bool) {
        self.hum_filter = on;
        self.switches.hum_filter.store(on, Ordering::Relaxed);
        self.changed();
    }

    pub fn set_rumble_filter(&mut self, on: bool) {
        self.rumble_filter = on;
        self.switches.rumble_filter.store(on, Ordering::Relaxed);
        self.changed();
    }

    pub fn set_smooth_switching(&mut self, on: bool) {
        self.smooth_switching = on;
        self.switches.smooth_switching.store(on, Ordering::Relaxed);
        self.changed();
    }
}

/// Where matching is with the station playing now
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LevelPhase {
    /// Nothing playing
    None,
    /// A station heard for the first time: still measuring it
    Learning,
    /// Its loudness is known
    Settled,
}

/// Which station may write a readout, and whether it is writing now.
///
/// The word holds the station's number above its lowest bit, and that bit
/// set while the station writes. A station writes only if it is still the
/// one (a compare-and-swap that also sets the bit), and the engine, once it
/// made another station the one or cleared the readout, waits for a write
/// already under way to end. So the last values of a station that is
/// stopped or fading out never land after the next station's, or after the
/// readout was cleared. Checked first and stored after, as before, they
/// could, in the few instructions between.
///
/// The audio thread never waits: it writes or gives up at once. Only the
/// engine waits, and for no longer than a write of a few stores takes.
/// The number goes up by one a station: it can't wrap in a lifetime.
#[derive(Debug, Default)]
struct ReadoutOwner(AtomicU64);

/// The lowest bit of [`ReadoutOwner`]: the station is writing
const WRITING: u64 = 1;

impl ReadoutOwner {
    /// A new station is the one; the last one can't write any more.
    /// Returns once a write of the last one has ended.
    fn claim(&self) -> u64 {
        let before = self.0.fetch_add(2, Ordering::AcqRel);
        self.wait_for_writes();
        (before >> 1) + 1
    }

    /// `write` if `owner` is still the one, all of it before a new one is
    /// made or the readout cleared. Never waits.
    #[inline(always)]
    fn write_if(&self, owner: u64, write: impl FnOnce()) {
        let mine = owner << 1;
        if self
            .0
            .compare_exchange(mine, mine | WRITING, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            write();
            // The number may have moved on meanwhile: only the bit is ours
            self.0.fetch_and(!WRITING, Ordering::Release);
        }
    }

    fn wait_for_writes(&self) {
        let mut spins = 0u32;
        while self.0.load(Ordering::Acquire) & WRITING != 0 {
            // The audio thread is a few stores from done, unless it was
            // preempted there: then let it run
            spins += 1;
            if spins < 64 {
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        }
    }
}

/// What station volume matching is doing now, written by the playing
/// station's [`LevelSource`](super::level::LevelSource) and read by the
/// app. Lock-free.
#[derive(Debug, Default)]
pub struct LevelReadout {
    /// The station allowed to write: one that is fading out or stopped
    /// can't
    owner: ReadoutOwner,
    phase: AtomicU8,
    /// Gain applied now, in dB (f32 bits)
    gain_db: AtomicU32,
    /// The station's measured loudness in LUFS (f32 bits); NaN until known
    loudness: AtomicU32,
}

impl LevelReadout {
    pub fn new_shared() -> Arc<Self> {
        let r = Arc::new(Self::default());
        r.clear();
        r
    }

    pub fn phase(&self) -> LevelPhase {
        match self.phase.load(Ordering::Relaxed) {
            1 => LevelPhase::Learning,
            2 => LevelPhase::Settled,
            _ => LevelPhase::None,
        }
    }

    /// The gain matching applies now, in dB
    pub fn gain_db(&self) -> f32 {
        f32::from_bits(self.gain_db.load(Ordering::Relaxed))
    }

    /// The station's loudness, once it is settled
    pub fn loudness_lufs(&self) -> Option<f32> {
        let l = f32::from_bits(self.loudness.load(Ordering::Relaxed));
        (self.phase() == LevelPhase::Settled && l.is_finite()).then_some(l)
    }

    /// Make a new station the writer
    pub(crate) fn claim(&self) -> u64 {
        self.owner.claim()
    }

    /// Write, if `owner` is still the writer
    pub(crate) fn set_if(
        &self,
        owner: u64,
        phase: LevelPhase,
        gain_db: f32,
        loudness: Option<f32>,
    ) {
        self.set_if_with(owner, phase, gain_db, loudness, || {});
    }

    /// [`set_if`](Self::set_if), with `between` run after the check and
    /// before the values are stored: the tests put the engine's steps
    /// there. Nothing is left of it in `set_if`.
    #[inline(always)]
    fn set_if_with(
        &self,
        owner: u64,
        phase: LevelPhase,
        gain_db: f32,
        loudness: Option<f32>,
        between: impl FnOnce(),
    ) {
        self.owner.write_if(owner, || {
            between();
            self.set(phase, gain_db, loudness);
        });
    }

    fn set(&self, phase: LevelPhase, gain_db: f32, loudness: Option<f32>) {
        let p = match phase {
            LevelPhase::None => 0,
            LevelPhase::Learning => 1,
            LevelPhase::Settled => 2,
        };
        self.phase.store(p, Ordering::Relaxed);
        self.gain_db.store(gain_db.to_bits(), Ordering::Relaxed);
        self.loudness
            .store(loudness.unwrap_or(f32::NAN).to_bits(), Ordering::Relaxed);
    }

    /// Nothing playing: and the last station can no longer write
    pub(crate) fn clear(&self) {
        self.owner.claim();
        self.set(LevelPhase::None, 0.0, None);
    }
}

/// The hum the Hum Filter is removing now, written by the playing
/// station's [`HumSource`](super::hum::HumSource) and read by the app.
/// Lock-free.
#[derive(Debug, Default)]
pub struct HumReadout {
    /// The station allowed to write (see [`LevelReadout`])
    owner: ReadoutOwner,
    /// The hum's frequency in Hz (the bits of an `f32`), 0 for none
    hz: AtomicU32,
}

impl HumReadout {
    pub fn new_shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The hum being removed, in Hz: near 50 or 60, where it really is
    pub fn hz(&self) -> Option<f32> {
        Some(f32::from_bits(self.hz.load(Ordering::Relaxed))).filter(|&hz| hz > 0.0)
    }

    pub(crate) fn claim(&self) -> u64 {
        self.owner.claim()
    }

    pub(crate) fn set_if(&self, owner: u64, hz: Option<f32>) {
        self.set_if_with(owner, hz, || {});
    }

    /// [`set_if`](Self::set_if) with `between` run after the check (see
    /// [`LevelReadout::set_if_with`])
    #[inline(always)]
    fn set_if_with(&self, owner: u64, hz: Option<f32>, between: impl FnOnce()) {
        self.owner.write_if(owner, || {
            between();
            self.hz
                .store(hz.unwrap_or(0.0).to_bits(), Ordering::Relaxed);
        });
    }

    /// Nothing playing: and the last station can no longer write
    pub(crate) fn clear(&self) {
        self.owner.claim();
        self.hz.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn everything_is_on_at_first() {
        let p = SoundParams::default();
        assert!(p.match_volume());
        assert_eq!(p.target(), LevelTarget::Normal);
        assert!(p.hum_filter() && p.rumble_filter() && p.smooth_switching());
        assert_eq!(
            p.hiss(),
            HissLevel::Off,
            "it changes the sound: off at first"
        );
        let s = p.switches();
        assert!(s.hum_filter() && s.rumble_filter() && s.smooth_switching());
        assert_eq!(s.hiss(), HissLevel::Off);
        assert_eq!(
            p.crackle(),
            CrackleLevel::Off,
            "it can soften a modern master's drums: off at first"
        );
        assert_eq!(s.crackle(), CrackleLevel::Off);
    }

    #[test]
    fn names_round_trip() {
        for t in [LevelTarget::Quiet, LevelTarget::Normal, LevelTarget::Loud] {
            assert_eq!(LevelTarget::parse(t.as_str()), Some(t));
        }
        assert_eq!(LevelTarget::parse("LOUD"), None);
        for h in [HissLevel::Off, HissLevel::Light, HissLevel::Strong] {
            assert_eq!(HissLevel::parse(h.as_str()), Some(h));
        }
        for c in [CrackleLevel::Off, CrackleLevel::Light, CrackleLevel::Strong] {
            assert_eq!(CrackleLevel::parse(c.as_str()), Some(c));
        }
        assert_eq!(CrackleLevel::parse("medium"), None);
    }

    #[test]
    fn switches_follow_the_settings() {
        let mut p = SoundParams::default();
        let s = p.switches();
        p.set_rumble_filter(false);
        p.set_smooth_switching(false);
        p.set_hum_filter(false);
        p.set_hiss(HissLevel::Strong);
        p.set_crackle(CrackleLevel::Light);
        assert!(!s.rumble_filter() && !s.smooth_switching() && !s.hum_filter());
        assert_eq!(s.hiss(), HissLevel::Strong);
        assert_eq!(s.crackle(), CrackleLevel::Light);
    }

    #[test]
    fn every_setter_counts_a_change() {
        let mut p = SoundParams::default();
        let g = p.generation();
        p.set_match_volume(false);
        p.set_target(LevelTarget::Loud);
        p.set_rumble_filter(false);
        p.set_smooth_switching(false);
        p.set_hum_filter(false);
        p.set_hiss(HissLevel::Light);
        p.set_crackle(CrackleLevel::Strong);
        assert_eq!(p.generation(), g + 7);
    }

    #[test]
    fn loudness_reads_back_only_once_settled() {
        let r = LevelReadout::new_shared();
        assert_eq!(r.phase(), LevelPhase::None);
        let me = r.claim();
        r.set_if(me, LevelPhase::Learning, -3.0, Some(-10.0));
        assert_eq!(r.loudness_lufs(), None);
        r.set_if(me, LevelPhase::Settled, -6.0, Some(-10.0));
        assert_eq!(r.loudness_lufs(), Some(-10.0));
        assert_eq!(r.gain_db(), -6.0);
    }

    #[test]
    fn only_the_latest_station_writes() {
        let r = LevelReadout::new_shared();
        let old = r.claim();
        let new = r.claim();
        r.set_if(old, LevelPhase::Settled, -6.0, Some(-10.0));
        assert_eq!(r.phase(), LevelPhase::None);
        r.set_if(new, LevelPhase::Learning, -7.0, None);
        assert_eq!(r.phase(), LevelPhase::Learning);
        r.clear();
        r.set_if(new, LevelPhase::Settled, -6.0, Some(-10.0));
        assert_eq!(r.phase(), LevelPhase::None);
    }

    // --- The readouts' owner ---

    /// Runs `engine` on a thread of its own while the audio thread is
    /// between its check and its stores (`write` puts its argument there).
    /// Returns once `engine` made a new owner and has had time to run on:
    /// it must still wait, the write not done.
    fn engine_during_write<'s>(
        s: &'s thread::Scope<'s, '_>,
        owner: &'s ReadoutOwner,
        was: u64,
        engine: impl FnOnce() + Send + 's,
    ) {
        let engine = s.spawn(engine);
        while owner.0.load(Ordering::SeqCst) >> 1 == was {
            thread::yield_now();
        }
        thread::sleep(Duration::from_millis(20));
        assert!(
            !engine.is_finished(),
            "the engine went on while a write was under way"
        );
    }

    #[test]
    fn a_stopped_stations_last_level_never_lands_after_the_clear() {
        // The audio thread checked it may write; the engine stops the
        // station and clears the readout; then the stores. They used to
        // land on the cleared readout: a stopped station's level shown
        // with nothing playing.
        let readout = LevelReadout::new_shared();
        let a = readout.claim();
        readout.set_if(a, LevelPhase::Settled, -3.0, Some(-20.0));
        thread::scope(|s| {
            readout.set_if_with(a, LevelPhase::Settled, -4.0, Some(-21.0), || {
                engine_during_write(s, &readout.owner, a, || readout.clear());
            });
        });
        assert_eq!(readout.phase(), LevelPhase::None);
        assert_eq!(readout.gain_db(), 0.0);
        assert_eq!(readout.loudness_lufs(), None);
        // And it can't write any more
        readout.set_if(a, LevelPhase::Settled, -4.0, Some(-21.0));
        assert_eq!(readout.phase(), LevelPhase::None);
    }

    #[test]
    fn a_fading_stations_last_level_never_lands_over_the_next_ones() {
        // The same with the next station claiming the readout and writing
        // its first level in between
        let readout = LevelReadout::new_shared();
        let a = readout.claim();
        thread::scope(|s| {
            readout.set_if_with(a, LevelPhase::Settled, -4.0, Some(-21.0), || {
                engine_during_write(s, &readout.owner, a, || {
                    let b = readout.claim();
                    readout.set_if(b, LevelPhase::Learning, 6.0, None);
                });
            });
        });
        assert_eq!(readout.phase(), LevelPhase::Learning);
        assert_eq!(readout.gain_db(), 6.0);
    }

    #[test]
    fn a_stopped_stations_last_hum_never_lands_after_the_clear() {
        let readout = HumReadout::new_shared();
        let a = readout.claim();
        thread::scope(|s| {
            readout.set_if_with(a, Some(50.0), || {
                engine_during_write(s, &readout.owner, a, || readout.clear());
            });
        });
        assert_eq!(readout.hz(), None);
        readout.set_if(a, Some(50.0));
        assert_eq!(readout.hz(), None);
    }

    #[test]
    fn a_readout_claimed_with_no_write_under_way_does_not_wait() {
        let readout = LevelReadout::new_shared();
        let a = readout.claim();
        let b = readout.claim();
        assert_eq!(b, a + 1);
        readout.set_if(a, LevelPhase::Settled, -4.0, None);
        assert_eq!(readout.phase(), LevelPhase::None, "a no longer writes");
        readout.set_if(b, LevelPhase::Settled, -4.0, None);
        assert_eq!(readout.gain_db(), -4.0);
    }

    #[test]
    fn a_cleared_readout_stays_clear_while_the_audio_thread_writes_on() {
        // On two threads at full speed: the audio thread writes a level
        // over and over, the engine clears the readout. From the clear on,
        // no write may land. Before, one could, from a write checked just
        // before the clear.
        const TIME: Duration = Duration::from_secs(1);
        let started = Instant::now();
        let mut rounds = 0;
        while rounds < 20 || started.elapsed() < TIME {
            rounds += 1;
            let readout = LevelReadout::new_shared();
            let a = readout.claim();
            let writing = AtomicBool::new(true);
            let writes = AtomicU64::new(0);
            let wrong = thread::scope(|s| {
                s.spawn(|| {
                    while writing.load(Ordering::Relaxed) {
                        readout.set_if(a, LevelPhase::Settled, -4.0, Some(-21.0));
                        writes.fetch_add(1, Ordering::Relaxed);
                    }
                });
                // Until the writes have begun
                while writes.load(Ordering::Relaxed) == 0 {
                    thread::yield_now();
                }
                readout.clear();
                let mut wrong = None;
                for _ in 0..2_000 {
                    if readout.phase() != LevelPhase::None || readout.gain_db() != 0.0 {
                        wrong = Some(readout.gain_db());
                    }
                }
                writing.store(false, Ordering::Relaxed);
                wrong
            });
            assert_eq!(wrong, None, "round {rounds}");
            assert_eq!(readout.phase(), LevelPhase::None, "round {rounds}");
        }
    }
}
