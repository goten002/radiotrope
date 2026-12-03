//! The streams of the station being played, and which is tried when one
//! doesn't connect
//!
//! A station plays its default stream. One that doesn't connect (its
//! address doesn't resolve, or nothing that can be played comes from it)
//! gives way to the station's next stream, in order, and only when the last
//! has failed too does the station show its error. A stream that has played
//! is past this: what happens to it later (a stall, an outage) is the
//! engine's and the reconnects' business, and those start the station again
//! with the stream that last played.
//!
//! The desktop app, its Scheduler and the terminal player all try a
//! station's streams this way.

use crate::text;

/// The streams of the current station, in the order they are tried
#[derive(Debug, Clone, Default)]
pub struct StreamList {
    /// The station's own address (its default stream's): what the rest of
    /// the player knows the station by, whichever stream plays
    station: String,
    /// The default stream first, then the backups in order; a stream is
    /// here once
    urls: Vec<String>,
    /// The stream a start begins with: the default, or the one that
    /// last played
    first: usize,
    /// How many streams gave up since the start
    failed: usize,
    /// The stream being tried hasn't played yet
    connecting: bool,
}

impl StreamList {
    /// The streams of the station at `url` (its default stream), with
    /// `backups` to try after it
    pub fn new(url: &str, backups: Vec<String>) -> Self {
        let mut urls = vec![url.to_string()];
        for backup in backups {
            if !backup.trim().is_empty() && !urls.contains(&backup) {
                urls.push(backup);
            }
        }
        Self {
            station: url.to_string(),
            urls,
            first: 0,
            failed: 0,
            connecting: true,
        }
    }

    /// Whether these are the streams of the station at `url`
    pub fn is_station(&self, url: &str) -> bool {
        !self.urls.is_empty() && self.station == url
    }

    /// Which stream is tried or playing: 0 for the default
    pub fn index(&self) -> usize {
        match self.urls.len() {
            0 => 0,
            len => (self.first + self.failed) % len,
        }
    }

    /// How many streams the station has
    pub fn count(&self) -> usize {
        self.urls.len()
    }

    /// The address of the stream tried or playing
    pub fn current(&self) -> &str {
        self.urls
            .get(self.index())
            .map_or(self.station.as_str(), String::as_str)
    }

    /// Which backup plays or is tried, as `stream 2 of 3`: `None` for the
    /// default (see [`text::backup_stream`])
    pub fn backup(&self) -> Option<String> {
        text::backup_stream(self.index(), self.count())
    }

    /// The station is started again (a reconnect): from the stream that
    /// last played, with every stream to try once more
    pub fn restart(&mut self) {
        self.failed = 0;
        self.connecting = true;
    }

    /// The stream being tried plays: a start begins with it from now on
    pub fn played(&mut self) {
        self.first = self.index();
        self.failed = 0;
        self.connecting = false;
    }

    /// The stream being tried didn't connect: move to the next one and
    /// give its address. `None`, changing nothing, when there is none left
    /// or the stream had played already.
    pub fn next_stream(&mut self) -> Option<&str> {
        if !self.connecting || self.failed + 1 >= self.urls.len() {
            return None;
        }
        self.failed += 1;
        Some(self.current())
    }

    /// Every stream of the station, the default first
    pub fn urls(&self) -> &[String] {
        &self.urls
    }

    /// Every stream was tried and none connected
    pub fn all_failed(&self) -> bool {
        self.connecting && !self.urls.is_empty() && self.failed + 1 >= self.urls.len()
    }

    /// More streams of the station were found after all of its own failed
    /// (the directory lists new addresses for it): they are tried next, in
    /// order, with [`next_stream`](Self::next_stream). Returns how many
    /// were new. Nothing is added, and 0 returned, unless
    /// [`all_failed`](Self::all_failed): a station that plays, or that
    /// still has streams to try, keeps to its own.
    pub fn extend_after_failure(&mut self, more: Vec<String>) -> usize {
        if !self.all_failed() {
            return 0;
        }
        let mut new = Vec::new();
        for url in more {
            if !url.trim().is_empty() && !self.urls.contains(&url) && !new.contains(&url) {
                new.push(url);
            }
        }
        let added = new.len();
        // The streams are tried from `first` round to the one before it:
        // the new ones go after the last one tried, which keeps the
        // default at 0
        if self.first == 0 {
            self.urls.extend(new);
        } else {
            self.urls.splice(self.first..self.first, new);
            self.first += added;
        }
        added
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_found_after_every_one_failed_are_tried_next() {
        let mut list = three();
        // Still streams of its own to try: nothing is taken
        assert_eq!(list.extend_after_failure(vec!["http://d".into()]), 0);
        list.next_stream();
        list.next_stream();
        assert!(list.next_stream().is_none());
        assert!(list.all_failed());
        // Known ones, empty ones and repeats aren't new
        let more = ["http://a", "http://d", " ", "http://d", "http://e"];
        assert_eq!(
            list.extend_after_failure(more.iter().map(|u| u.to_string()).collect()),
            2
        );
        assert_eq!(list.count(), 5);
        assert!(!list.all_failed());
        assert_eq!(list.next_stream(), Some("http://d"));
        assert_eq!(list.index(), 3);
        assert_eq!(list.next_stream(), Some("http://e"));
        assert!(list.next_stream().is_none());
        // The station is still the one at its default
        assert!(list.is_station("http://a"));
        assert_eq!(list.urls()[0], "http://a");
    }

    #[test]
    fn streams_found_for_a_station_that_began_with_a_backup_keep_the_order() {
        let mut list = three();
        // The second stream played before; a reconnect begins with it
        list.next_stream();
        list.played();
        list.restart();
        assert_eq!(list.current(), "http://b");
        assert_eq!(list.next_stream(), Some("http://c"));
        assert_eq!(list.next_stream(), Some("http://a"));
        assert!(list.next_stream().is_none());
        assert_eq!(list.extend_after_failure(vec!["http://d".into()]), 1);
        assert_eq!(list.next_stream(), Some("http://d"));
        assert!(list.next_stream().is_none());
        assert_eq!(list.urls()[0], "http://a");
        // It plays: the next start begins with it, then the others
        list.played();
        list.restart();
        assert_eq!(list.current(), "http://d");
        assert_eq!(list.next_stream(), Some("http://b"));
    }

    #[test]
    fn a_station_that_played_takes_no_new_streams() {
        let mut list = three();
        list.played();
        assert!(!list.all_failed());
        assert_eq!(list.extend_after_failure(vec!["http://d".into()]), 0);
        assert_eq!(list.count(), 3);
    }

    fn three() -> StreamList {
        StreamList::new("http://a", vec!["http://b".into(), "http://c".into()])
    }

    #[test]
    fn the_default_is_tried_first_then_the_backups_in_order() {
        let mut list = three();
        assert_eq!(
            (list.current(), list.index(), list.count()),
            ("http://a", 0, 3)
        );
        assert_eq!(list.next_stream(), Some("http://b"));
        assert_eq!((list.current(), list.index()), ("http://b", 1));
        assert_eq!(list.next_stream(), Some("http://c"));
        // The last one failed too: the station fails
        assert_eq!(list.next_stream(), None);
        assert_eq!(list.current(), "http://c");
        assert!(list.is_station("http://a"));
        assert!(!list.is_station("http://b"));
    }

    #[test]
    fn a_backup_says_which_stream_of_how_many() {
        let mut list = three();
        assert_eq!(list.backup(), None);
        list.next_stream();
        assert_eq!(list.backup().as_deref(), Some("stream 2 of 3"));
    }

    #[test]
    fn a_station_with_one_stream_has_nothing_to_fall_back_to() {
        let mut list = StreamList::new("http://a", Vec::new());
        assert_eq!(list.count(), 1);
        assert_eq!(list.next_stream(), None);
        assert_eq!(list.current(), "http://a");
        // No station yet
        let mut none = StreamList::default();
        assert_eq!((none.count(), none.index(), none.current()), (0, 0, ""));
        assert_eq!(none.next_stream(), None);
        assert!(!none.is_station(""));
    }

    #[test]
    fn a_backup_listed_twice_or_empty_or_the_default_again_is_tried_once() {
        let mut list = StreamList::new(
            "http://a",
            vec![
                "http://b".into(),
                "http://a".into(),
                " ".into(),
                "http://b".into(),
            ],
        );
        assert_eq!(list.count(), 2);
        assert_eq!(list.next_stream(), Some("http://b"));
        assert_eq!(list.next_stream(), None);
    }

    #[test]
    fn a_stream_that_played_isnt_replaced_when_it_fails_later() {
        let mut list = three();
        list.played();
        assert_eq!(list.next_stream(), None);
        assert_eq!(list.current(), "http://a");
    }

    #[test]
    fn a_reconnect_starts_with_the_stream_that_last_played_and_tries_them_all() {
        let mut list = three();
        assert_eq!(list.next_stream(), Some("http://b"));
        list.played();
        // The station is started again after an outage
        list.restart();
        assert_eq!((list.current(), list.index()), ("http://b", 1));
        assert_eq!(list.next_stream(), Some("http://c"));
        assert_eq!(list.next_stream(), Some("http://a"));
        assert_eq!(list.next_stream(), None);
        // And again: the backup that played is still first
        list.restart();
        assert_eq!(list.current(), "http://b");
    }
}
