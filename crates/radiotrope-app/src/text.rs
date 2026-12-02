//! Text helpers for the UI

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

    #[test]
    fn drop_last_takes_one_whole_character() {
        assert_eq!(drop_last("jazz"), "jaz");
        assert_eq!(drop_last("café"), "caf");
        assert_eq!(drop_last("£"), "");
        assert_eq!(drop_last(""), "");
    }
}
