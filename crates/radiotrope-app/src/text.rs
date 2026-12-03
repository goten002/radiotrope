//! Text helpers for the UI

use std::time::{Duration, Instant};

use crate::config::ui::{SEARCH_TYPING_PAUSE, SEARCH_TYPING_WAIT_MAX};

/// Digit with the widest advance in the bundled Inter font (SemiBold and
/// Regular); "1" is the narrowest
const WIDEST_DIGIT: char = '4';

/// `text` with every ASCII digit replaced by the widest one, for sizing a
/// label whose digits change (a timer, a file size) so it doesn't shift
/// width on every tick. Inter's default digits are proportional and Slint
/// can't turn on its tabular figures.
pub fn steady_digits(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_ascii_digit() { WIDEST_DIGIT } else { c })
        .collect()
}

/// `text` without its last character (a whole `char`, so "café" loses
/// the "é"): the on-screen keyboard's Backspace
pub fn drop_last(text: &str) -> String {
    let mut chars = text.chars();
    chars.next_back();
    chars.as_str().to_string()
}

/// A typed name is searched once it has this many letters or digits.
/// One letter finds too much to be of use, and costs a request per key.
pub const SEARCH_MIN_CHARS: usize = 2;

/// The name to search for: `text` trimmed. While it is typed (`typed`), a
/// text too short to search is "", which lists what the filters give:
/// fewer than [`SEARCH_MIN_CHARS`] letters or digits, where one Chinese
/// or Japanese character, or one Korean syllable, is a word and enough.
/// Punctuation and spaces don't count.
pub fn search_name(text: &str, typed: bool) -> String {
    let text = text.trim();
    if !typed {
        return text.to_string();
    }
    let weight: usize = text
        .chars()
        .filter(|c| c.is_alphanumeric())
        .map(|c| {
            if is_word_character(c) {
                SEARCH_MIN_CHARS
            } else {
                1
            }
        })
        .sum();
    if weight >= SEARCH_MIN_CHARS {
        text.to_string()
    } else {
        String::new()
    }
}

/// A character that is a word on its own: Han ideographs, the Japanese
/// kana and Korean Hangul syllables
fn is_word_character(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF     // Hiragana, Katakana
        | 0x3400..=0x4DBF   // CJK Extension A
        | 0x4E00..=0x9FFF   // CJK Unified Ideographs
        | 0xAC00..=0xD7AF   // Hangul syllables
        | 0xF900..=0xFAFF   // CJK Compatibility Ideographs
        | 0x20000..=0x3FFFF // CJK Extensions B and on
    )
}

/// How long Search Stations waits after a key before it searches what is
/// typed: a little longer than the typist's own gap between keys, so a
/// word is searched once, when they pause, and not between its letters.
/// The gap is the middle one of the last three (one quick double letter,
/// or one hesitation, doesn't change it). A gap of
/// [`SEARCH_TYPING_PAUSE`] or more is a pause and tells nothing of the
/// pace.
#[derive(Default)]
pub struct TypingPace {
    last_key: Option<Instant>,
    /// The last gaps between keys, the newest last
    gaps: [Option<Duration>; 3],
}

impl TypingPace {
    /// A key came at `now`. How long to wait for the next before the text
    /// is searched: never less than `shortest` (the wait of a fast typist)
    /// and never more than [`SEARCH_TYPING_WAIT_MAX`], unless `shortest`
    /// is.
    pub fn key(&mut self, now: Instant, shortest: Duration) -> Duration {
        if let Some(last) = self.last_key.replace(now) {
            let gap = now.saturating_duration_since(last);
            if gap < SEARCH_TYPING_PAUSE {
                self.gaps.rotate_left(1);
                self.gaps[2] = Some(gap);
            }
        }
        let mut known: Vec<Duration> = self.gaps.iter().flatten().copied().collect();
        known.sort();
        // The middle of three; of two the longer; the only one
        let Some(gap) = known.get(known.len() / 2) else {
            return shortest;
        };
        // 40% over the gap: the next key of an even typist comes sooner
        let wait = *gap + *gap * 2 / 5;
        wait.clamp(shortest, SEARCH_TYPING_WAIT_MAX.max(shortest))
    }
}

pub use radiotrope_library::text::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_digits_replaces_only_digits() {
        assert_eq!(steady_digits("Playing 01:17"), "Playing 44:44");
        assert_eq!(steady_digits("REC 0:01 · 71.1 KB"), "REC 4:44 · 44.4 KB");
        assert_eq!(steady_digits("Stopped"), "Stopped");
        assert_eq!(steady_digits(""), "");
    }

    #[test]
    fn a_typed_name_is_searched_from_two_letters_or_one_cjk_character() {
        // Under the minimum: the filters' list
        assert_eq!(search_name("", true), "");
        assert_eq!(search_name("j", true), "");
        assert_eq!(search_name(" j  ", true), "");
        assert_eq!(search_name("é", true), "");
        assert_eq!(search_name("!!", true), "", "punctuation doesn't count");
        assert_eq!(search_name("j!", true), "");
        // Enough
        assert_eq!(search_name("ja", true), "ja");
        assert_eq!(search_name(" jazz fm ", true), "jazz fm");
        assert_eq!(search_name("94", true), "94");
        assert_eq!(search_name("ελ", true), "ελ");
        // One character is a word in Chinese, Japanese and Korean
        assert_eq!(search_name("台", true), "台");
        assert_eq!(search_name("ラ", true), "ラ");
        assert_eq!(search_name("음", true), "음");
        // Enter searches what is there, however short
        assert_eq!(search_name(" j ", false), "j");
        assert_eq!(search_name("", false), "");
    }

    /// The waits after each key of a word typed with `gaps` (ms) between
    /// its keys
    fn waits(pace: &mut TypingPace, shortest: u64, gaps: &[u64]) -> Vec<u64> {
        let mut now = Instant::now();
        let mut waits = vec![pace.key(now, Duration::from_millis(shortest))];
        for gap in gaps {
            now += Duration::from_millis(*gap);
            waits.push(pace.key(now, Duration::from_millis(shortest)));
        }
        waits.iter().map(|wait| wait.as_millis() as u64).collect()
    }

    #[test]
    fn the_wait_after_a_key_follows_the_typist() {
        // A fast typist: the shortest wait, after every key
        let fast = waits(&mut TypingPace::default(), 200, &[80; 9]);
        assert_eq!(fast, [200; 10]);
        assert_eq!(waits(&mut TypingPace::default(), 200, &[140; 9]), [200; 10]);
        // A slow one: longer than their gap from the second key on, so the
        // word is searched once, at its end (the first key alone is too
        // short a name to search)
        let slow = waits(&mut TypingPace::default(), 200, &[400; 9]);
        assert_eq!(slow[0], 200);
        assert!(slow[1..].iter().all(|wait| *wait == 560), "{slow:?}");
        let average = waits(&mut TypingPace::default(), 200, &[250; 9]);
        assert!(average[1..].iter().all(|wait| *wait == 350), "{average:?}");
        // Never longer than the longest wait
        let slower = waits(&mut TypingPace::default(), 200, &[900; 4]);
        assert!(slower[1..].iter().all(|wait| *wait == 600), "{slower:?}");
        // Taps on the on-screen keyboard: its own shortest wait
        let taps = waits(&mut TypingPace::default(), 350, &[300; 5]);
        assert_eq!(taps, [350, 420, 420, 420, 420, 420]);
        let longest = waits(&mut TypingPace::default(), 700, &[650; 2]);
        assert_eq!(longest, [700; 3], "the shortest wait is kept");
    }

    #[test]
    fn one_odd_gap_doesnt_change_the_wait() {
        // A slow typist's quick double letter
        let mut pace = TypingPace::default();
        let slow = waits(&mut pace, 200, &[400, 400, 400, 90, 400, 400]);
        assert_eq!(slow[3..], [560; 4], "{slow:?}");
        // A fast typist who stops to think: the gap is not their pace
        let mut pace = TypingPace::default();
        let fast = waits(&mut pace, 200, &[100, 100, 100, 700, 100, 100]);
        assert_eq!(fast, [200; 7]);
        // A pause between two words tells nothing; the pace is remembered
        let mut pace = TypingPace::default();
        waits(&mut pace, 200, &[400; 5]);
        let mut now = Instant::now() + Duration::from_secs(60);
        assert_eq!(pace.key(now, Duration::from_millis(200)).as_millis(), 560);
        // and it is learned again from someone else's keys
        for _ in 0..2 {
            now += Duration::from_millis(100);
            pace.key(now, Duration::from_millis(200));
        }
        now += Duration::from_millis(100);
        assert_eq!(pace.key(now, Duration::from_millis(200)).as_millis(), 200);
    }

    #[test]
    fn drop_last_takes_one_whole_character() {
        assert_eq!(drop_last("jazz"), "jaz");
        assert_eq!(drop_last("café"), "caf");
        assert_eq!(drop_last("£"), "");
        assert_eq!(drop_last(""), "");
    }
}
