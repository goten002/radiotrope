//! Upkeep of the disk caches: logo files named by old ids, and the daily trim

use std::sync::{Arc, Mutex};

use radiotrope_app::data::cache::trim_dir_to_size;
use radiotrope_app::data::favorites::FavoritesManager;
use radiotrope_app::data::types::{FavoriteSort, Station};
use radiotrope_app::network::browse_logos::BrowseLogos;
use radiotrope_app::network::logo::LogoService;

use crate::app::controller::fresh_streams::{self, BatchLookup};
use crate::app::state::AppSnapshot;
use crate::context::lock;

/// The file in the logo cache folder that says the logos have their
/// current names (see [`migrate_logo_ids`])
const IDS_MIGRATED: &str = "ids-migrated";

/// The most the cached API responses may take on disk: past it, the
/// oldest are removed. A whole list read to its end (Search Stations'
/// pages, 12,000 stations) is about 10 MB.
const API_CACHE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Logos cached by builds before the stable favorite ids (FNV-1a) are named
/// by the old id. Give them the current name before anything looks them up,
/// and before the startup cleanup takes them for orphans and deletes them.
/// A rename per logo, once: a note in the cache folder then says it was
/// done, and later starts only look for that note (the search for old
/// names is several file checks per favorite). A cache that is cleared
/// loses the note with the logos, and has nothing to rename.
pub(crate) fn migrate_logo_ids(
    favorites: &Mutex<FavoritesManager>,
    last_station: Option<&Station>,
    logo_service: &LogoService,
) {
    use radiotrope_app::data::types::{legacy_url_to_id, url_to_id};
    let done = logo_service.cache().dir().join(IDS_MIGRATED);
    if done.exists() {
        return;
    }
    let urls: Vec<String> = {
        let favs = lock(favorites);
        favs.sorted(FavoriteSort::Manual)
            .into_iter()
            .map(|f| f.url().to_string())
            .chain(last_station.map(|s| s.url.clone()))
            .collect()
    };
    let renamed = urls
        .iter()
        .filter(|url| {
            logo_service
                .cache()
                .rename_id(&legacy_url_to_id(url), &url_to_id(url))
        })
        .count();
    if renamed > 0 {
        eprintln!("Logo cache: renamed {renamed} logo(s) to the current favorite ids");
    }
    // With no favorites nothing was learned: they may not have loaded
    // (a damaged file, recovered later)
    if !urls.is_empty() {
        let _ = std::fs::write(done, "");
    }
}

/// What the daily trim works on
pub(crate) struct Upkeep {
    pub(crate) favorites: Arc<Mutex<FavoritesManager>>,
    /// The favorites were read at startup. When they couldn't be, nothing
    /// that goes by them is touched: they may be recovered later.
    pub(crate) favorites_loaded: bool,
    pub(crate) shared_state: Arc<Mutex<AppSnapshot>>,
    pub(crate) logo_service: Arc<LogoService>,
    pub(crate) browse_logos: Arc<BrowseLogos>,
    /// The cached directory answers; none when their folder can't be made
    pub(crate) api_cache: Option<radiotrope_app::network::ApiCache>,
    /// Asks the directory about several stations at once, for the
    /// favorites' monthly check; none leaves the check out
    pub(crate) lookup: Option<BatchLookup>,
}

/// What one pass of the daily trim changed that the window shows or the
/// favorites file holds
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct UpkeepDone {
    /// Favorite logos downloaded again
    pub(crate) logos_refreshed: usize,
    /// Favorites looked up in the directory (changed or not): to be saved
    pub(crate) favorites_checked: usize,
}

impl Upkeep {
    /// One pass: API responses older than a month, browser logos not shown
    /// for 90 days, the oldest of either past a size (64 MB of responses,
    /// 150 MB of logos), and the logos of stations that are neither
    /// favorites nor the one in the player.
    ///
    /// **Nothing of a favorite is removed here, by age or by size**: its
    /// station is in the favorites file, which no pass touches, and its
    /// logo is in a folder of its own that is trimmed only of logos no
    /// favorite has. What is out of date (a logo a month old, a directory
    /// station not looked up for a month) is fetched again, and what is
    /// there stays when that fails: with no network a pass removes nothing
    /// a favorite needs.
    ///
    /// From the second pass on (`first` false), what is remembered of the
    /// favorites' logo files is read again first, in case another program
    /// changed them.
    pub(crate) fn pass(&self, first: bool) -> UpkeepDone {
        use radiotrope_app::config::caches::ORPHAN_LOGO_MIN_AGE;
        let mut done = UpkeepDone::default();
        if let Some(cache) = &self.api_cache {
            cache.prune(radiotrope_app::config::providers::API_CACHE_MAX_AGE);
            trim_dir_to_size(cache.dir(), API_CACHE_MAX_BYTES);
        }
        self.browse_logos.remove_unused();
        self.browse_logos.trim_to_size();
        if !self.favorites_loaded {
            return done;
        }
        let favs: Vec<radiotrope_app::data::types::Favorite> =
            lock(&self.favorites).all().into_iter().cloned().collect();
        if !first {
            let ids = favs.iter().map(|f| f.id()).collect();
            self.logo_service.cache().reindex(&ids);
        }
        // Download again the favorite logos that are out of date (a
        // month old, or from another URL); a failed one keeps the old
        let stale: Vec<_> = favs
            .iter()
            .filter(|f| self.logo_service.is_stale(*f))
            .cloned()
            .collect();
        done.logos_refreshed = self.logo_service.prefetch(&stale);
        let mut valid: std::collections::HashSet<String> = favs.iter().map(|f| f.id()).collect();
        // The station in the player keeps its logo even when it isn't a
        // favorite
        let playing = lock(&self.shared_state).station_url.clone();
        valid.extend(playing.map(|url| radiotrope_app::data::types::url_to_id(&url)));
        let removed = self
            .logo_service
            .cache()
            .cleanup_orphaned(&valid, ORPHAN_LOGO_MIN_AGE);
        if removed > 0 {
            eprintln!("Logo cache: cleaned up {removed} orphaned image(s)");
        }
        done.favorites_checked = self.check_favorites();
        done
    }

    /// Look up in the directory the favorites from it that weren't for a
    /// month (see `FAVORITE_CHECK_AFTER`), the longest-waiting first, in
    /// one request for the pass (`FAVORITE_CHECKS_PER_PASS` of them at
    /// most), and take in the streams it lists that they lack.
    ///
    /// Nothing of a favorite is taken away, whatever the directory says:
    /// - a station it has gives the favorite the streams it lacks;
    /// - a station it merged into another does the same, and the favorite
    ///   takes the other's directory id, to be found under it next time;
    /// - a station it no longer has leaves the favorite as it is.
    ///
    /// With no answer (the directory isn't in reach) nothing is marked,
    /// and all stay due. Returns how many were looked up.
    fn check_favorites(&self) -> usize {
        use radiotrope_app::config::providers::{FAVORITE_CHECKS_PER_PASS, FAVORITE_CHECK_AFTER};
        use radiotrope_app::providers::DirectoryAnswer;
        let Some(lookup) = &self.lookup else {
            return 0;
        };
        let now = fresh_streams::now_secs();
        let due = lock(&self.favorites).directory_checks_due(
            now,
            FAVORITE_CHECK_AFTER,
            FAVORITE_CHECKS_PER_PASS,
        );
        if due.is_empty() {
            return 0;
        }
        let ids: Vec<String> = due
            .iter()
            .map(|(_, directory_id)| directory_id.clone())
            .collect();
        let answers = match lookup(&ids) {
            // An answer for each, or it is no answer
            Ok(answers) if answers.len() == due.len() => answers,
            _ => return 0,
        };
        let max = crate::stream_edit::MAX_STREAMS;
        let mut favorites = lock(&self.favorites);
        for ((id, _), answer) in due.iter().zip(&answers) {
            match answer {
                DirectoryAnswer::Found(station) => {
                    favorites.directory_checked(id, Some(station), now, max)
                }
                DirectoryAnswer::Merged(survivor) => {
                    favorites.directory_merged(id, survivor, now, max)
                }
                DirectoryAnswer::Missing => favorites.directory_checked(id, None, now, max),
            };
        }
        due.len()
    }
}

/// Trim the disk caches on a thread of their own, now and then once a day
/// (see [`Upkeep::pass`]). `logos_refreshed` is called when favorite
/// logos were downloaded again, `favorites_checked` when favorites were
/// looked up in the directory and are to be saved.
pub(crate) fn prune_caches_daily(
    upkeep: Upkeep,
    logos_refreshed: impl Fn() + Send + 'static,
    favorites_checked: impl Fn() + Send + 'static,
) {
    use radiotrope_app::config::caches::PRUNE_EVERY;
    let spawned = std::thread::Builder::new()
        .name("cache-prune".into())
        .spawn(move || {
            let mut first = true;
            loop {
                let done = upkeep.pass(first);
                if done.logos_refreshed > 0 {
                    logos_refreshed();
                }
                if done.favorites_checked > 0 {
                    favorites_checked();
                }
                first = false;
                std::thread::sleep(PRUNE_EVERY);
            }
        });
    if let Err(e) = spawned {
        eprintln!("Failed to start the cache prune thread: {e}");
    }
}

/// Favorites must work with no network, however long it is gone: these
/// tests run the daily trim, a restart and the play path with every
/// address unreachable.
#[cfg(test)]
mod offline_tests {
    use super::*;
    use radiotrope_app::data::cache::ImageCache;
    use radiotrope_app::data::favorites::PlayMetadata;
    use radiotrope_app::data::types::{Favorite, HasLogo, Stream};
    use radiotrope_app::error::AppError;
    use radiotrope_app::network::ApiCache;
    use radiotrope_app::providers::radiotrope::PROVIDER_ID;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
    use std::time::{Duration, SystemTime};

    /// Nothing listens here: every request fails at once, as with the
    /// network gone
    const UNREACHABLE: &str = "http://127.0.0.1:1";
    const FAVORITES: usize = 30;
    const DAY: Duration = Duration::from_secs(24 * 3600);

    fn temp_dir(name: &str) -> PathBuf {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "radiotrope_offline_{name}_{}_{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn png(shade: u8) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(64, 64, image::Rgba([shade, 40, 90, 255]));
        let mut png = Vec::new();
        image
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        png
    }

    fn set_age(path: &Path, age: Duration) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
    }

    fn favorite(i: usize) -> Favorite {
        let url = format!("{UNREACHABLE}/station-{i}/main");
        let station = Station::new(format!("Station {i}"), &url)
            .with_streams(vec![
                Stream::new(&url),
                Stream::new(format!("{UNREACHABLE}/station-{i}/backup")),
            ])
            .with_provider(PROVIDER_ID, Some(format!("st_{i:013}")))
            .with_logo(format!("{UNREACHABLE}/logos/{i}.png?v=1"));
        let mut favorite = Favorite::from_station(station);
        // Saved long ago: its logo and its directory data are both due
        favorite.added_at = fresh_streams::now_secs() - 400 * 24 * 3600;
        favorite
    }

    /// A player's files as a year of use leaves them, in `root`: the
    /// favorites file, every favorite's logo (a year old), an orphaned
    /// logo, and directory answers past their size cap
    fn a_year_old_player(root: &Path) -> PathBuf {
        let path = root.join("config").join("favorites.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let logos = ImageCache::with_dir(root.join("cache/logos")).unwrap();
        let mut favorites = FavoritesManager::new();
        for i in 0..FAVORITES {
            let favorite = favorite(i);
            let key = favorite.logo_cache_key();
            logos.put_thumbnail(&key, &png(i as u8)).unwrap();
            logos.set_source(&key, favorite.station.logo_url.as_deref().unwrap());
            for ext in ["png", "src"] {
                set_age(&logos.dir().join(format!("{key}.{ext}")), 365 * DAY);
            }
            favorites.add(favorite).unwrap();
        }
        favorites.save_to(&path).unwrap();
        // The logo of a station that was a favorite once
        logos.put_thumbnail("00000000deadbeef", &png(1)).unwrap();
        set_age(&logos.dir().join("00000000deadbeef.png"), 2 * DAY);

        // 100 MB of directory answers, some older than a month
        let api = ApiCache::with_dir(root.join("cache/api")).unwrap();
        let megabyte = vec![b' '; 1024 * 1024];
        for i in 0..100 {
            api.put(&format!("GET page {i}"), &megabyte);
        }
        for (i, entry) in std::fs::read_dir(api.dir()).unwrap().flatten().enumerate() {
            set_age(&entry.path(), (i as u32 % 45) * DAY);
        }
        path
    }

    /// The player started on `root`'s files, as `main` starts it
    fn start(root: &Path, favorites_path: &Path, lookup: Option<BatchLookup>) -> Upkeep {
        let favorites = FavoritesManager::load_from(favorites_path).unwrap();
        let logos = ImageCache::with_dir(root.join("cache/logos")).unwrap();
        let browse = ImageCache::with_dir(root.join("cache/browse-logos")).unwrap();
        Upkeep {
            favorites: Arc::new(Mutex::new(favorites)),
            favorites_loaded: true,
            shared_state: Arc::new(Mutex::new(AppSnapshot::default())),
            logo_service: Arc::new(LogoService::with_cache(logos).unwrap()),
            browse_logos: Arc::new(BrowseLogos::with_cache(browse)),
            api_cache: ApiCache::with_dir(root.join("cache/api")),
            lookup,
        }
    }

    fn dir_size(dir: &Path) -> u64 {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter_map(|e| e.metadata().ok())
            .map(|m| m.len())
            .sum()
    }

    /// Every favorite is there with its streams and its logo, and plays
    /// from what is stored
    fn assert_favorites_whole(upkeep: &Upkeep) {
        let favorites = lock(&upkeep.favorites);
        assert_eq!(favorites.count(), FAVORITES);
        for i in 0..FAVORITES {
            let expected = favorite(i);
            let stored = favorites
                .get(&expected.id())
                .expect("the favorite is there");
            assert_eq!(stored.station.streams, expected.station.streams);
            assert_eq!(stored.station.logo_url, expected.station.logo_url);
            // Its logo, decoded as the list shows it, with no request
            let logo = upkeep.logo_service.get_cached_row_rgba(stored);
            assert!(logo.is_some(), "favorite {i} lost its logo");
            // What a play of it is given: its own streams, though all
            // that is asked for is its address
            let play = favorites.resolve_play(PlayMetadata {
                url: expected.url().to_string(),
                backups: Vec::new(),
                name: None,
                logo_url: None,
                country: None,
                station: None,
                provider_id: None,
            });
            assert_eq!(play.url, expected.url());
            assert_eq!(play.backups, expected.station.backups());
            assert_eq!(play.name.as_deref(), Some(expected.name()));
        }
    }

    #[test]
    fn with_no_network_favorites_keep_their_data_and_logos_through_trims_and_restarts() {
        let root = temp_dir("trim");
        let favorites_path = a_year_old_player(&root);
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let offline: BatchLookup = Arc::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            Err(AppError::NotFound("no network".into()))
        });

        let upkeep = start(&root, &favorites_path, Some(offline.clone()));
        let api_dir = upkeep.api_cache.as_ref().unwrap().dir().to_path_buf();
        assert!(dir_size(&api_dir) > API_CACHE_MAX_BYTES);
        // Every logo is a year old and due again; so is every lookup
        assert!(lock(&upkeep.favorites)
            .all()
            .into_iter()
            .all(|f| upkeep.logo_service.is_stale(f)));

        // The startup pass and the next day's, with no network
        let started = std::time::Instant::now();
        assert_eq!(upkeep.pass(true), UpkeepDone::default());
        assert_eq!(upkeep.pass(false), UpkeepDone::default());
        eprintln!("two offline passes took {:?}", started.elapsed());

        // The trims did their work on what is nobody's...
        assert!(dir_size(&api_dir) <= API_CACHE_MAX_BYTES);
        assert!(
            std::fs::read_dir(&api_dir).unwrap().flatten().all(|e| {
                let age = e.metadata().unwrap().modified().unwrap().elapsed();
                age.unwrap_or_default() < 30 * DAY + DAY
            }),
            "answers older than a month are gone"
        );
        assert!(!upkeep.logo_service.cache().has("00000000deadbeef"));
        // ...and the favorites have all of theirs
        assert_favorites_whole(&upkeep);
        // One request a pass, and it learned the directory is away
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        // Nothing was marked as looked up: all are still due
        assert!(!lock(&upkeep.favorites).is_dirty());

        // Quit, and start again with no network
        drop(upkeep);
        let upkeep = start(&root, &favorites_path, Some(offline));
        assert_favorites_whole(&upkeep);
        assert_eq!(upkeep.pass(true), UpkeepDone::default());
        assert_favorites_whole(&upkeep);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn favorites_that_couldnt_be_read_cost_no_logo() {
        let root = temp_dir("unread");
        let favorites_path = a_year_old_player(&root);
        let mut upkeep = start(&root, &favorites_path, None);
        // As `main` goes on when the favorites file is damaged
        upkeep.favorites = Arc::new(Mutex::new(FavoritesManager::new()));
        upkeep.favorites_loaded = false;
        upkeep.pass(true);
        // The file is recovered: every logo is still there
        upkeep.favorites = Arc::new(Mutex::new(
            FavoritesManager::load_from(&favorites_path).unwrap(),
        ));
        assert_favorites_whole(&upkeep);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn back_online_the_monthly_check_asks_once_and_only_adds() {
        use radiotrope_app::config::providers::FAVORITE_CHECKS_PER_PASS;
        let root = temp_dir("check");
        let favorites_path = a_year_old_player(&root);
        // The directory: station 3 moved its main stream, station 4 was
        // retired, station 5 was merged into station 905, the rest are as
        // stored
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let directory: BatchLookup = Arc::new(move |ids: &[String]| {
            use radiotrope_app::providers::DirectoryAnswer;
            count.fetch_add(1, Ordering::SeqCst);
            Ok(ids
                .iter()
                .map(|id| {
                    let i: usize = id.trim_start_matches("st_").parse().unwrap();
                    match i {
                        3 => {
                            let mut station = favorite(3).station;
                            let moved = format!("{UNREACHABLE}/station-3/moved");
                            let backup = station.streams[1].clone();
                            station.set_streams(vec![Stream::new(&moved), backup], &moved);
                            DirectoryAnswer::Found(station)
                        }
                        4 => DirectoryAnswer::Missing,
                        5 => DirectoryAnswer::Merged(favorite(905).station),
                        _ => DirectoryAnswer::Found(favorite(i).station),
                    }
                })
                .collect())
        });
        let upkeep = start(&root, &favorites_path, Some(directory));
        let done = upkeep.pass(true);
        // All of them in one request
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        assert_eq!(
            done.favorites_checked,
            FAVORITES.min(FAVORITE_CHECKS_PER_PASS)
        );
        // The logos' host is still away: none was refreshed, none lost
        assert_eq!(done.logos_refreshed, 0);

        let favorites = lock(&upkeep.favorites);
        let moved = favorites
            .get(&favorite(3).id())
            .expect("at its own address");
        let urls: Vec<&str> = moved
            .station
            .streams
            .iter()
            .map(|s| s.url.as_str())
            .collect();
        assert_eq!(
            urls,
            [
                format!("{UNREACHABLE}/station-3/main"),
                format!("{UNREACHABLE}/station-3/backup"),
                format!("{UNREACHABLE}/station-3/moved"),
            ]
        );
        // The retired one is whole
        let retired = favorites.get(&favorite(4).id()).unwrap();
        assert_eq!(retired.station.streams, favorite(4).station.streams);
        assert!(upkeep.logo_service.get_cached_row_rgba(retired).is_some());
        // The merged one is still at its own address, with its name, its
        // streams first and its logo, and is the other station's from
        // now on
        let merged = favorites
            .get(&favorite(5).id())
            .expect("at its own address");
        assert_eq!(merged.name(), "Station 5");
        assert_eq!(
            merged.station.provider_id,
            favorite(905).station.provider_id
        );
        let urls: Vec<&str> = merged
            .station
            .streams
            .iter()
            .map(|s| s.url.as_str())
            .collect();
        assert_eq!(
            urls,
            [
                format!("{UNREACHABLE}/station-5/main"),
                format!("{UNREACHABLE}/station-5/backup"),
                format!("{UNREACHABLE}/station-905/main"),
                format!("{UNREACHABLE}/station-905/backup"),
            ]
        );
        assert_eq!(merged.station.logo_url, favorite(5).station.logo_url);
        assert!(upkeep.logo_service.get_cached_row_rgba(merged).is_some());
        // All are looked up for the month: the next pass asks nobody
        assert!(favorites.is_dirty());
        assert_eq!(favorites.all().len(), FAVORITES);
        drop(favorites);
        assert_eq!(upkeep.pass(false).favorites_checked, 0);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_edited_favorite_keeps_its_logo_when_the_new_one_cant_be_fetched() {
        let root = temp_dir("edit");
        let favorites_path = a_year_old_player(&root);
        let upkeep = start(&root, &favorites_path, None);
        let old = favorite(0);
        let new_url = format!("{UNREACHABLE}/station-0/renamed");
        let update = radiotrope_app::data::types::FavoriteUpdate::new()
            .name("Renamed")
            .url(new_url.clone());
        lock(&upkeep.favorites).update(&old.id(), update).unwrap();
        let new = lock(&upkeep.favorites)
            .get_by_url(&new_url)
            .cloned()
            .unwrap();
        assert_ne!(new.id(), old.id(), "the id follows the address");

        crate::favorites_ui::keep_logo_of_edited(&upkeep.logo_service, Some(&old), &new);
        assert!(upkeep.logo_service.get_cached_row_rgba(&new).is_some());
        // And the trim doesn't take it for an orphan
        upkeep.pass(false);
        assert!(upkeep.logo_service.get_cached_row_rgba(&new).is_some());

        // A logo the user removed is removed
        let mut cleared = new.clone();
        cleared.station.logo_url = None;
        crate::favorites_ui::keep_logo_of_edited(&upkeep.logo_service, Some(&new), &cleared);
        assert!(upkeep.logo_service.get_cached_row_rgba(&cleared).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
