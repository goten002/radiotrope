//! A station that fails to play is looked up in the directory again
//!
//! What the player knows of a station can be old: a search result is kept
//! for a day, a favorite for as long as it is one. When every stream of a
//! directory station fails before any plays, the directory is asked for
//! the station past the cache (see `StationProvider::get_station_fresh`).
//! Streams it lists that the station didn't have are tried next, and a
//! favorite takes them in, so it plays the next time without asking.
//!
//! Nothing here can make things worse: a directory that can't be reached,
//! that no longer has the station, or that lists nothing new leaves the
//! station's failure showing as it was.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;

use radiotrope_app::data::favorites::FavoritesManager;
use radiotrope_app::data::types::Station;
use radiotrope_app::providers::radiotrope::RadiotropeProvider;
use radiotrope_app::providers::{DirectoryAnswer, StationProvider};

use super::play_report;
use crate::app::state::AppCommand;

/// A station is looked up again at most this often: an outage's retries
/// fail every half minute, and the directory needn't hear of each
pub const LOOKUP_AGAIN_AFTER: Duration = Duration::from_secs(10 * 60);

/// A station none of whose streams connected
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedStation {
    /// The station's address (its default stream's)
    pub url: String,
    /// Every stream that was tried
    pub tried: Vec<String>,
    /// The `play_seq` of the start that failed
    pub play_seq: u64,
}

/// Told of a station none of whose streams connected
pub type StreamFinder = Arc<dyn Fn(FailedStation) + Send + Sync>;

/// Gives the directory's station of an id, asked past the cache
pub type Lookup = Arc<dyn Fn(&str) -> radiotrope_app::error::Result<Option<Station>> + Send + Sync>;

/// Gives what the directory says now of each of several stations, by
/// their ids: one answer per id, in the order asked. An error when the
/// directory gave no answer.
pub type BatchLookup =
    Arc<dyn Fn(&[String]) -> radiotrope_app::error::Result<Vec<DirectoryAnswer>> + Send + Sync>;

/// The Radiotrope directory the lookups ask
fn directory() -> Option<&'static RadiotropeProvider> {
    static DIRECTORY: OnceLock<Option<RadiotropeProvider>> = OnceLock::new();
    DIRECTORY
        .get_or_init(|| RadiotropeProvider::new().ok())
        .as_ref()
}

/// The [`Lookup`] the player uses: the Radiotrope directory
pub fn directory_lookup() -> Lookup {
    Arc::new(|id: &str| match directory() {
        Some(directory) => directory.get_station_fresh(id),
        None => Ok(None),
    })
}

/// The [`BatchLookup`] the player uses: the Radiotrope directory, asked
/// for all the stations in one request
pub fn directory_batch_lookup() -> BatchLookup {
    Arc::new(|ids: &[String]| match directory() {
        Some(directory) => directory.lookup_stations(ids),
        None => Err(radiotrope_app::error::AppError::Config(
            "No station directory".into(),
        )),
    })
}

/// The finder the controller is given. For a station from the directory
/// (a favorite saved from it, or one just picked from it) it asks `lookup`
/// on a thread of its own, sends the controller the streams that weren't
/// tried, and calls `favorite_changed` when a favorite took them in (to
/// save it and show it).
pub fn finder(
    favorites: Arc<Mutex<FavoritesManager>>,
    commands: Sender<AppCommand>,
    lookup: Lookup,
    favorite_changed: Arc<dyn Fn() + Send + Sync>,
) -> StreamFinder {
    let asked = Mutex::new(Asked::default());
    Arc::new(move |failed: FailedStation| {
        // The lookup goes on by itself, on its thread
        let _ = begin(
            failed,
            Instant::now(),
            &asked,
            &favorites,
            &commands,
            &lookup,
            &favorite_changed,
        );
    })
}

/// The stations looked up lately, by their address, and when
#[derive(Default)]
struct Asked(HashMap<String, Instant>);

impl Asked {
    /// Whether the station at `url` may be looked up at `now`: it wasn't
    /// in the last [`LOOKUP_AGAIN_AFTER`]. If so, it counts as looked up
    /// at `now`.
    fn may_ask(&mut self, url: &str, now: Instant) -> bool {
        self.0
            .retain(|_, at| now.saturating_duration_since(*at) < LOOKUP_AGAIN_AFTER);
        if self.0.contains_key(url) {
            return false;
        }
        self.0.insert(url.to_string(), now);
        true
    }
}

/// What the finder does with a station that failed at `now`: the lookup's
/// thread, or `None` when there is nothing to ask (not a directory
/// station, or one asked about lately)
fn begin(
    failed: FailedStation,
    now: Instant,
    asked: &Mutex<Asked>,
    favorites: &Arc<Mutex<FavoritesManager>>,
    commands: &Sender<AppCommand>,
    lookup: &Lookup,
    favorite_changed: &Arc<dyn Fn() + Send + Sync>,
) -> Option<std::thread::JoinHandle<()>> {
    let station = {
        let favorites = favorites.lock().unwrap_or_else(|e| e.into_inner());
        play_report::play_to_report(&failed.url, true, &favorites)
    }?;
    if !asked
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .may_ask(&failed.url, now)
    {
        return None;
    }
    let (favorites, commands) = (favorites.clone(), commands.clone());
    let (lookup, favorite_changed) = (lookup.clone(), favorite_changed.clone());
    std::thread::Builder::new()
        .name("find-streams".into())
        .spawn(move || {
            let found = look_up(&failed, &station, &lookup, &favorites);
            if found.favorite_changed {
                favorite_changed();
            }
            if !found.streams.is_empty() {
                let _ = commands.send(AppCommand::MoreStreams {
                    play_seq: failed.play_seq,
                    streams: found.streams,
                });
            }
        })
        .ok()
}

/// What a lookup after a failed play found
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Found {
    /// The directory's streams of the station that weren't tried, in its
    /// order
    pub streams: Vec<String>,
    /// The station is a favorite, which took in what the directory says
    pub favorite_changed: bool,
}

/// Ask `lookup` for `station`, which failed as `failed` says
pub(crate) fn look_up(
    failed: &FailedStation,
    station: &Station,
    lookup: &Lookup,
    favorites: &Mutex<FavoritesManager>,
) -> Found {
    let Some(id) = station.provider_id.as_deref() else {
        return Found::default();
    };
    // Not reached, or no longer there: the station stays as it is
    let Ok(Some(fresh)) = lookup(id) else {
        return Found::default();
    };
    if fresh.provider_id.as_deref() != Some(id) {
        return Found::default();
    }
    let streams: Vec<String> = fresh
        .streams
        .iter()
        .map(|s| s.url.clone())
        .filter(|url| !failed.tried.contains(url))
        .collect();
    let favorite_changed = {
        let mut favorites = favorites.lock().unwrap_or_else(|e| e.into_inner());
        let id = favorites.get_by_url(&failed.url).map(|f| f.id());
        id.is_some_and(|id| {
            favorites.directory_checked(
                &id,
                Some(&fresh),
                now_secs(),
                crate::stream_edit::MAX_STREAMS,
            )
        })
    };
    Found {
        streams,
        favorite_changed,
    }
}

/// Now, in seconds since 1970
pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use radiotrope_app::data::types::{Favorite, Stream};
    use radiotrope_app::error::AppError;
    use radiotrope_app::providers::radiotrope::PROVIDER_ID;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const OLD: &str = "http://old.example/live";
    const BACKUP: &str = "http://old.example/backup";
    const NEW: &str = "http://new.example/live";
    const ID: &str = "st_0000000000001";

    fn stored() -> Station {
        Station::new("Moved FM", OLD)
            .with_streams(vec![Stream::new(OLD), Stream::new(BACKUP)])
            .with_provider(PROVIDER_ID, Some(ID.to_string()))
    }

    /// What the directory says now: the main stream moved
    fn fresh() -> Station {
        Station::new("Moved FM", NEW)
            .with_streams(vec![Stream::new(NEW), Stream::new(BACKUP)])
            .with_provider(PROVIDER_ID, Some(ID.to_string()))
    }

    fn failed() -> FailedStation {
        FailedStation {
            url: OLD.into(),
            tried: vec![OLD.into(), BACKUP.into()],
            play_seq: 7,
        }
    }

    fn answering(station: Option<Station>) -> (Lookup, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let lookup: Lookup = Arc::new(move |id| {
            assert_eq!(id, ID);
            count.fetch_add(1, Ordering::SeqCst);
            Ok(station.clone())
        });
        (lookup, asked)
    }

    fn favorites_with(station: Option<Station>) -> Arc<Mutex<FavoritesManager>> {
        let mut favorites = FavoritesManager::new();
        if let Some(station) = station {
            favorites.add(Favorite::from_station(station)).unwrap();
        }
        Arc::new(Mutex::new(favorites))
    }

    #[test]
    fn a_favorite_takes_in_the_stream_it_didnt_have_and_keeps_its_own() {
        let favorites = favorites_with(Some(stored()));
        let (lookup, _) = answering(Some(fresh()));
        let found = look_up(&failed(), &stored(), &lookup, &favorites);
        assert_eq!(found.streams, [NEW]);
        assert!(found.favorite_changed);

        let favorites = favorites.lock().unwrap();
        let favorite = favorites.get_by_url(OLD).expect("still at its address");
        let urls: Vec<&str> = favorite
            .station
            .streams
            .iter()
            .map(|s| s.url.as_str())
            .collect();
        assert_eq!(urls, [OLD, BACKUP, NEW]);
        // The next play has it as a backup without asking anyone
        assert_eq!(favorite.station.backups(), [BACKUP, NEW]);
        assert!(favorites.is_dirty());
    }

    #[test]
    fn a_station_that_isnt_a_favorite_gets_the_streams_too() {
        let favorites = favorites_with(None);
        let (lookup, _) = answering(Some(fresh()));
        let found = look_up(&failed(), &stored(), &lookup, &favorites);
        assert_eq!(found.streams, [NEW]);
        assert!(!found.favorite_changed);
    }

    #[test]
    fn no_directory_no_station_or_nothing_new_changes_nothing() {
        let favorites = favorites_with(Some(stored()));
        let before = favorites.lock().unwrap().get_by_url(OLD).cloned();
        let offline: Lookup = Arc::new(|_| Err(AppError::NotFound("no network".into())));
        assert_eq!(
            look_up(&failed(), &stored(), &offline, &favorites),
            Found::default()
        );
        let (retired, _) = answering(None);
        assert_eq!(
            look_up(&failed(), &stored(), &retired, &favorites),
            Found::default()
        );
        // Not reached, or retired: the favorite is as it was, and wasn't
        // marked as looked up
        assert_eq!(favorites.lock().unwrap().get_by_url(OLD).cloned(), before);

        // The directory lists what the player has: nothing to try
        let (same, _) = answering(Some(stored()));
        let found = look_up(&failed(), &stored(), &same, &favorites);
        assert!(found.streams.is_empty());
        assert!(!found.favorite_changed);
    }

    #[test]
    fn the_finder_sends_the_streams_and_asks_once_in_a_while() {
        let favorites = favorites_with(Some(stored()));
        let (lookup, asked) = answering(Some(fresh()));
        let (tx, rx) = crossbeam_channel::unbounded();
        let changed = Arc::new(AtomicUsize::new(0));
        let count = changed.clone();
        let favorite_changed: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
        });
        let lately = Mutex::new(Asked::default());
        let start = Instant::now();
        let begin = |failed: FailedStation, now: Instant| {
            begin(
                failed,
                now,
                &lately,
                &favorites,
                &tx,
                &lookup,
                &favorite_changed,
            )
        };
        // Whether a lookup begins is decided at once; the test waits for
        // the lookup itself to end, not for a set time
        let looked_up = begin(failed(), start).expect("a lookup begins");
        looked_up.join().unwrap();
        match rx.try_recv().unwrap() {
            AppCommand::MoreStreams { play_seq, streams } => {
                assert_eq!(play_seq, 7);
                assert_eq!(streams, [NEW]);
            }
            _ => panic!("expected the streams"),
        }
        assert_eq!(changed.load(Ordering::SeqCst), 1);
        assert_eq!(asked.load(Ordering::SeqCst), 1);

        // An outage's retries of the same station: none is looked up
        // until ten minutes have passed
        let retry = |play_seq| FailedStation {
            play_seq,
            ..failed()
        };
        assert!(begin(retry(8), start + Duration::from_secs(30)).is_none());
        let nearly = LOOKUP_AGAIN_AFTER - Duration::from_secs(1);
        assert!(begin(retry(9), start + nearly).is_none());
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        let again = begin(retry(10), start + LOOKUP_AGAIN_AFTER).expect("due again");
        again.join().unwrap();
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        // The favorite has the stream by now: nothing new to send or save
        assert!(matches!(
            rx.try_recv().unwrap(),
            AppCommand::MoreStreams { play_seq: 10, .. }
        ));
        assert_eq!(changed.load(Ordering::SeqCst), 1);

        // A custom station is nobody's to look up
        let custom = FailedStation {
            url: "http://custom.example/live".into(),
            tried: vec!["http://custom.example/live".into()],
            play_seq: 11,
        };
        assert!(begin(custom, start).is_none());
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn each_station_has_its_own_ten_minutes() {
        let mut asked = Asked::default();
        let start = Instant::now();
        let minute = Duration::from_secs(60);
        assert!(asked.may_ask("http://a", start));
        assert!(asked.may_ask("http://b", start + 5 * minute));
        assert!(!asked.may_ask("http://a", start + 9 * minute));
        // A refusal doesn't start the ten minutes again
        assert!(asked.may_ask("http://a", start + 10 * minute));
        assert!(!asked.may_ask("http://b", start + 10 * minute));
        assert!(asked.may_ask("http://b", start + 15 * minute));
        // Those that are due again are forgotten
        assert!(asked.may_ask("http://c", start + 60 * minute));
        assert_eq!(asked.0.len(), 1);
    }
}
