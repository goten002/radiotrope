//! Favorites management
//!
//! In-memory management of favorite stations. Another radiotrope process
//! (an agent's own player) may save the same file: what it saved is taken
//! in before each change and save here (see
//! [`FavoritesManager::reload_if_changed`]).
//!
//! Plays and listening time are kept in stats.json next to favorites.json
//! ([`StationStats`]), so favorites.json changes only when a favorite does.

use crate::data::storage::{self, FileStamp};
use crate::data::types::{
    url_to_id, Favorite, FavoriteFilter, FavoriteSort, FavoriteUpdate, StationStats,
};
use crate::error::{AppError, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

/// Favorites data file name
const FAVORITES_FILE: &str = "favorites.json";

/// Favorites file format version for migrations. 2: plays and listening
/// time moved to [`STATS_FILE`]
const FAVORITES_VERSION: u32 = 2;

/// Plays and listening time, in the favorites file's folder
pub const STATS_FILE: &str = "stats.json";

/// Stats file format version
const STATS_VERSION: u32 = 1;

/// How long the stats of a station that is no longer a favorite are kept
/// after it was last played, so adding it back brings them back
const ORPHAN_STATS_SECS: u64 = 90 * 24 * 60 * 60;

/// Metadata describing a station to play (see [`FavoritesManager::resolve_play`])
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlayMetadata {
    /// The full selection, including stream order and audio details, when known.
    pub station: Option<Arc<crate::data::types::Station>>,
    /// The stream to play: the station's default
    pub url: String,
    /// The station's other streams, tried in this order when `url`
    /// doesn't connect
    pub backups: Vec<String>,
    pub name: Option<String>,
    pub logo_url: Option<String>,
    pub country: Option<String>,
    /// Provider-specific station ID (e.g. the Radiotrope directory's `st_…` ID)
    pub provider_id: Option<String>,
}

impl PlayMetadata {
    /// What playing `station` takes: its default stream, the others as
    /// backups, and what it shows
    pub fn of(station: &crate::data::types::Station) -> Self {
        Self {
            station: Some(Arc::new(station.clone())),
            url: station.url.clone(),
            backups: station.backups(),
            name: Some(station.name.clone()),
            logo_url: station.logo_url.clone(),
            country: station.country.clone(),
            provider_id: station.provider_id.clone(),
        }
    }
}

/// The favorites as they were before the last list taken in, in the
/// favorites file's folder, for [`FavoritesManager::undo_import`]
pub const BEFORE_IMPORT_FILE: &str = "favorites.before-import.json";

/// How long [`BEFORE_IMPORT_FILE`] is kept. The desktop no longer offers
/// Undo Import, so after this the old list is only clutter.
const BEFORE_IMPORT_KEPT: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// How a list of favorites from elsewhere (another player, a file) is
/// taken in
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportMode {
    /// Add the stations not here yet, at the end; the ones here stay as
    /// they are
    Add,
    /// Become the list: its stations, details and order
    Replace,
}

/// What taking in a list did, or would do
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ImportOutcome {
    /// Stations new here
    pub added: usize,
    /// Stations here already whose details change (Replace)
    pub updated: usize,
    /// Stations no longer favorites (Replace)
    pub removed: usize,
    /// Stations here already and left as they are
    pub kept: usize,
    /// Stations not added because the favorites are full (Add)
    pub over_cap: usize,
    /// Whether the stations both lists have change order (Replace)
    pub reordered: bool,
}

impl ImportOutcome {
    /// Whether taking the list in changes anything
    pub fn changes(&self) -> bool {
        self.added > 0 || self.updated > 0 || self.removed > 0 || self.reordered
    }
}

/// Favorites file structure
#[derive(Debug, Serialize, Deserialize)]
struct FavoritesFile {
    version: u32,
    favorites: Vec<Favorite>,
}

/// [`FavoritesFile`] as read back: each favorite is parsed on its own, so
/// one damaged entry doesn't cost all the others
#[derive(Deserialize)]
struct StoredFavoritesFile {
    #[serde(default)]
    version: u32,
    favorites: Vec<serde_json::Value>,
}

/// An explicit edit to a shared favorites file.
pub enum FavoriteEdit {
    Add(Box<Favorite>),
    Remove(String),
}

/// The stats file: plays and listening time by favorite id
#[derive(Debug, Serialize, Deserialize)]
struct StatsFile {
    version: u32,
    #[serde(default)]
    stations: HashMap<String, StationStats>,
}

impl Default for FavoritesFile {
    fn default() -> Self {
        Self {
            version: FAVORITES_VERSION,
            favorites: Vec::new(),
        }
    }
}

/// Manages favorites in memory
///
/// Uses URL hash as ID, so lookups by URL are O(1).
#[derive(Clone)]
pub struct FavoritesManager {
    /// All favorites by ID (which is derived from URL hash)
    favorites: HashMap<String, Favorite>,
    /// Whether there are unsaved changes
    dirty: bool,
    /// Monotonically increasing generation counter, bumped on every mutation
    generation: u64,
    /// The file the favorites were loaded from or last saved to
    path: Option<PathBuf>,
    /// That file's stamp when this manager last read or wrote it
    seen: Option<FileStamp>,
    /// The favorites as that read or write left them: what differs from
    /// them now are the changes made here
    base: HashMap<String, Favorite>,
    /// Plays and listening time by favorite id, kept for a while after a
    /// favorite is removed
    stats: HashMap<String, StationStats>,
    /// Whether the stats have unsaved changes
    stats_dirty: bool,
    /// The stats file's stamp when this manager last read or wrote it
    stats_seen: Option<FileStamp>,
    /// The stats as that read or write left them
    stats_base: HashMap<String, StationStats>,
    /// The favorites removed in this run. Their stats are kept until the
    /// next start whatever their age: Undo puts a favorite back with them.
    removed_here: HashSet<String>,
    /// How many saves were run on this manager, so a save run on a copy
    /// (see [`begin_save`](Self::begin_save)) knows when it was overtaken
    saves: u64,
}

/// A save taken out of a [`FavoritesManager`] with
/// [`begin_save`](FavoritesManager::begin_save): what it held then.
/// [`write`](Self::write) needs no manager, so the mutex around one is free
/// while the disk is.
pub struct SaveJob {
    path: PathBuf,
    /// The manager as it was: the save is run on it
    copy: FavoritesManager,
    taken: Taken,
}

/// What a manager held when a [`SaveJob`] was taken from it
struct Taken {
    favorites: HashMap<String, Favorite>,
    stats: HashMap<String, StationStats>,
    saves: u64,
}

/// A [`SaveJob`] that was run, for
/// [`finish_save`](FavoritesManager::finish_save)
pub struct SaveDone {
    copy: FavoritesManager,
    taken: Taken,
    result: Result<()>,
}

impl SaveJob {
    /// Lock the favorites folder, take in what another player saved, and
    /// write. This is the slow part: the file lock is waited for up to 3 s.
    pub fn write(mut self) -> SaveDone {
        let result = self.copy.save_to(&self.path);
        SaveDone {
            copy: self.copy,
            taken: self.taken,
            result,
        }
    }
}

impl FavoritesManager {
    /// Create a new empty manager
    pub fn new() -> Self {
        Self {
            favorites: HashMap::new(),
            dirty: false,
            generation: 0,
            path: None,
            seen: None,
            base: HashMap::new(),
            stats: HashMap::new(),
            stats_dirty: false,
            stats_seen: None,
            stats_base: HashMap::new(),
            removed_here: HashSet::new(),
            saves: 0,
        }
    }

    /// Current generation counter (incremented on every mutation)
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Load favorites from default storage location
    ///
    /// Also tidies the settings folder once per run (see [`tidy_folder`]).
    pub fn load() -> Result<Self> {
        let path = storage::data_path(FAVORITES_FILE)?;
        static TIDIED: std::sync::Once = std::sync::Once::new();
        if let Some(dir) = path.parent() {
            TIDIED.call_once(|| {
                tidy_folder(dir, SystemTime::now());
            });
        }
        Self::load_from(&path)
    }

    /// Load favorites from a specific path
    pub fn load_from(path: &Path) -> Result<Self> {
        let mut manager = Self::new();
        // Taken before the read, so a save in between shows as a change
        let seen = storage::stamp(path);

        if let Some(file) = storage::load_from::<StoredFavoritesFile>(path)? {
            manager.favorites = read_entries(file, path);
        }

        manager.path = Some(path.to_path_buf());
        manager.seen = seen;
        manager.base = manager.favorites.clone();
        manager.dirty = false;

        let stats_path = stats_path_for(path);
        manager.stats_seen = storage::stamp(&stats_path);
        match storage::load_from::<StatsFile>(&stats_path) {
            Ok(Some(file)) => manager.stats = file.stations,
            Ok(None) => {}
            Err(e) => eprintln!("Stats: {e}"),
        }
        manager.stats_base = manager.stats.clone();
        Ok(manager)
    }

    /// Read favorites without recovery writes. Invalid entries or an unreadable
    /// file are reported to the caller, and only a missing file starts empty.
    pub fn observe(path: &Path) -> Result<Self> {
        let mut manager = Self::new();
        manager.seen = storage::stamp(path);
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let file: StoredFavoritesFile = serde_json::from_str(&text)
                    .map_err(|e| AppError::Config(format!("Invalid favorites: {e}")))?;
                for entry in file.favorites {
                    let favorite: Favorite = serde_json::from_value(entry)
                        .map_err(|e| AppError::Config(format!("Invalid favorite: {e}")))?;
                    manager.favorites.insert(favorite.id(), favorite);
                }
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && path
                        .symlink_metadata()
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) => {}
            Err(error) => {
                return Err(AppError::Config(format!(
                    "Can't read {}: {error}",
                    path.display()
                )));
            }
        }
        manager.path = Some(path.to_path_buf());
        manager.base = manager.favorites.clone();
        Ok(manager)
    }

    /// Refresh a read-only snapshot when the file changes.
    pub fn refresh_observed(&mut self, path: &Path) -> Result<bool> {
        if self.path.as_deref() == Some(path) && self.seen == storage::stamp(path) {
            return Ok(false);
        }
        *self = Self::observe(path)?;
        Ok(true)
    }

    /// Apply an explicit favorites edit to the latest readable file under the
    /// same lock used by desktop saves.
    pub fn edit_file(path: &Path, edit: FavoriteEdit) -> Result<Self> {
        let _lock = lock_for_save(path)?;
        let mut manager = Self::observe(path)?;
        // add/remove normally reload from disk. This snapshot already holds
        // the lock and must use the strict read above.
        manager.path = None;
        match edit {
            FavoriteEdit::Add(favorite) => {
                let station = &favorite.station;
                if manager
                    .find_match(&station.url, station.provider_id.as_deref())
                    .is_none()
                {
                    manager.add(*favorite)?;
                }
            }
            FavoriteEdit::Remove(id) => {
                if manager.get(&id).is_some() {
                    manager.remove(&id)?;
                }
            }
        }
        manager.path = Some(path.to_path_buf());
        if manager.dirty {
            manager.write_favorites(path)?;
        }
        Ok(manager)
    }

    /// Where the stats are kept, next to the favorites file
    fn stats_path(&self) -> Option<PathBuf> {
        self.path.as_deref().map(stats_path_for)
    }

    /// Take in what another radiotrope process saved to the file since this
    /// manager last read or wrote it. A favorite changed here since then
    /// keeps the change made here (it is saved next); every other favorite
    /// becomes the other process's, removals included. Returns whether the
    /// favorites changed.
    ///
    /// A missing or damaged file is no news: the next save writes it anew.
    pub fn reload_if_changed(&mut self) -> bool {
        let stats = self.reload_stats(false);
        self.reload_favorites(false) || stats
    }

    fn reload_favorites(&mut self, force_read: bool) -> bool {
        let Some(path) = self.path.clone() else {
            return false;
        };
        let stamp = storage::stamp(&path);
        if stamp.is_none() || (!force_read && stamp == self.seen) {
            return false;
        }
        // Before the read, as at load
        self.seen = stamp;
        let theirs = match storage::parse_file::<StoredFavoritesFile>(&path) {
            Ok(Some(file)) => read_entries(file, &path),
            Ok(None) => return false,
            Err(e) => {
                eprintln!("Favorites: {e}");
                return false;
            }
        };

        // The changes made here, on top of what the other process saved
        let mut merged = theirs.clone();
        for id in self.favorites.keys().chain(self.base.keys()) {
            let ours = self.favorites.get(id);
            if ours != self.base.get(id) {
                match ours {
                    Some(favorite) => merged.insert(id.clone(), favorite.clone()),
                    None => merged.remove(id),
                };
            }
        }
        self.base = theirs;
        if merged == self.favorites {
            return false;
        }
        self.favorites = merged;
        self.generation += 1;
        true
    }

    /// [`reload_if_changed`](Self::reload_if_changed) for the stats: the
    /// stations whose stats changed here keep them, the others take what
    /// the other process saved
    fn reload_stats(&mut self, force_read: bool) -> bool {
        let Some(path) = self.stats_path() else {
            return false;
        };
        let stamp = storage::stamp(&path);
        if stamp.is_none() || (!force_read && stamp == self.stats_seen) {
            return false;
        }
        self.stats_seen = stamp;
        let theirs = match storage::parse_file::<StatsFile>(&path) {
            Ok(Some(file)) => file.stations,
            Ok(None) => return false,
            Err(e) => {
                eprintln!("Stats: {e}");
                return false;
            }
        };
        let mut merged = theirs.clone();
        for id in self.stats.keys().chain(self.stats_base.keys()) {
            let ours = self.stats.get(id);
            if ours != self.stats_base.get(id) {
                match ours {
                    Some(stats) => merged.insert(id.clone(), *stats),
                    None => merged.remove(id),
                };
            }
        }
        // Another player dropped the old stats of a favorite removed here:
        // they stay here, for its Undo
        for id in &self.removed_here {
            if let Some(stats) = self.stats.get(id) {
                merged.entry(id.clone()).or_insert(*stats);
            }
        }
        self.stats_base = theirs;
        if merged == self.stats {
            return false;
        }
        self.stats = merged;
        true
    }

    /// Save favorites to default storage location
    pub fn save(&mut self) -> Result<()> {
        let path = storage::data_path(FAVORITES_FILE)?;
        self.save_to(&path)
    }

    /// Save favorites to a specific path
    ///
    /// What another process saved there since is kept too (see
    /// [`reload_if_changed`](Self::reload_if_changed)).
    /// The directory's lock covers the reload and both writes, including
    /// saves after importing or undoing an import.
    pub fn save_to(&mut self, path: &Path) -> Result<()> {
        if !self.dirty && !self.stats_dirty {
            return Ok(());
        }
        let _lock = lock_for_save(path)?;
        self.saves += 1;
        if self.path.as_deref() != Some(path) {
            // A file this manager hasn't read: the favorites already in it
            // stay, next to the ones here (stats too)
            self.path = Some(path.to_path_buf());
            self.seen = None;
            self.base.clear();
            self.stats_seen = None;
            self.stats_base.clear();
        }
        self.reload_stats(true);
        self.reload_favorites(true);

        if self.dirty {
            self.write_favorites(path)?;
        }

        if self.stats_dirty {
            self.drop_old_orphan_stats();
            let file = StatsFile {
                version: STATS_VERSION,
                stations: self.stats.clone(),
            };
            self.stats_seen = Some(storage::save_to_stamped(&stats_path_for(path), &file)?);
            self.stats_base = self.stats.clone();
            self.stats_dirty = false;
        }
        Ok(())
    }

    /// The first half of a save that doesn't hold the manager while the
    /// disk is written: what there is to save to the default location, or
    /// `None` when nothing changed. Run it with [`SaveJob::write`] (with
    /// the manager's mutex let go), then hand the result to
    /// [`finish_save`](Self::finish_save).
    pub fn begin_save(&self) -> Result<Option<SaveJob>> {
        if !self.is_dirty() {
            return Ok(None);
        }
        Ok(self.begin_save_to(&storage::data_path(FAVORITES_FILE)?))
    }

    /// [`begin_save`](Self::begin_save) to a specific path
    pub fn begin_save_to(&self, path: &Path) -> Option<SaveJob> {
        self.is_dirty().then(|| SaveJob {
            path: path.to_path_buf(),
            copy: self.clone(),
            taken: Taken {
                favorites: self.favorites.clone(),
                stats: self.stats.clone(),
                saves: self.saves,
            },
        })
    }

    /// The second half: note what `done` wrote. What changed here while it
    /// was written stays, and stays to be saved; what another player had
    /// saved is taken in. Returns how the save went: after an error what
    /// wasn't written is still unsaved here.
    pub fn finish_save(&mut self, done: SaveDone) -> Result<()> {
        let SaveDone {
            copy,
            taken,
            result,
        } = done;
        // Saved here meanwhile: that save took this one's file in, or this
        // one took in that save's
        if self.saves != taken.saves {
            return result;
        }
        self.saves += 1;
        // Still to be written on the copy: that write failed
        if !copy.dirty {
            let mut favorites = copy.favorites;
            for id in self.favorites.keys().chain(taken.favorites.keys()) {
                let ours = self.favorites.get(id);
                if ours != taken.favorites.get(id) {
                    match ours {
                        Some(favorite) => favorites.insert(id.clone(), favorite.clone()),
                        None => favorites.remove(id),
                    };
                }
            }
            if favorites != self.favorites {
                self.favorites = favorites;
                self.generation += 1;
            }
            self.path = copy.path;
            self.seen = copy.seen;
            self.base = copy.base;
            self.dirty = self.favorites != self.base;
        }
        if !copy.stats_dirty {
            let mut stats = copy.stats;
            for id in self.stats.keys().chain(taken.stats.keys()) {
                let ours = self.stats.get(id);
                if ours != taken.stats.get(id) {
                    match ours {
                        Some(s) => stats.insert(id.clone(), *s),
                        None => stats.remove(id),
                    };
                }
            }
            self.stats = stats;
            self.stats_seen = copy.stats_seen;
            self.stats_base = copy.stats_base;
            self.stats_dirty = self.stats != self.stats_base;
        }
        result
    }

    fn write_favorites(&mut self, path: &Path) -> Result<()> {
        let file = FavoritesFile {
            version: FAVORITES_VERSION,
            favorites: self.favorites.values().cloned().collect(),
        };
        self.seen = Some(storage::save_to_stamped(path, &file)?);
        self.base = self.favorites.clone();
        self.dirty = false;
        Ok(())
    }

    /// Forget the stats of stations that are no longer favorites and
    /// weren't played for [`ORPHAN_STATS_SECS`]. Not those of a favorite
    /// removed in this run: its Undo puts it back with its stats, however
    /// long ago it was played. They go at a save after the next start.
    fn drop_old_orphan_stats(&mut self) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let favorites = &self.favorites;
        let removed_here = &self.removed_here;
        self.stats.retain(|id, stats| {
            favorites.contains_key(id)
                || removed_here.contains(id)
                || stats
                    .last_played
                    .is_some_and(|t| now.saturating_sub(t) < ORPHAN_STATS_SECS)
        });
    }

    /// Force save to default location (ignore dirty flag)
    pub fn force_save(&mut self) -> Result<()> {
        self.dirty = true;
        self.save()
    }

    /// Force save to a specific path (ignore dirty flag)
    pub fn force_save_to(&mut self, path: &Path) -> Result<()> {
        self.dirty = true;
        self.save_to(path)
    }

    /// Check if there are unsaved changes
    pub fn is_dirty(&self) -> bool {
        self.dirty || self.stats_dirty
    }

    /// The plays and listening time of the favorite with this id (all zero
    /// when it was never played)
    pub fn stats(&self, id: &str) -> StationStats {
        self.stats.get(id).copied().unwrap_or_default()
    }

    /// Add a new favorite
    pub fn add(&mut self, favorite: Favorite) -> Result<()> {
        self.reload_if_changed();
        let id = favorite.id();
        // Check for duplicate (ID is derived from URL, so same URL = same ID)
        if self.favorites.contains_key(&id) {
            return Err(AppError::Config(format!(
                "A favorite with URL '{}' already exists",
                favorite.url()
            )));
        }

        // Place at end of list: sort_order = max + 1
        let max_order = self
            .favorites
            .values()
            .map(|f| f.sort_order)
            .max()
            .unwrap_or(-1);
        let mut favorite = favorite;
        favorite.sort_order = max_order.saturating_add(1);

        self.favorites.insert(id, favorite);
        self.dirty = true;
        self.generation += 1;
        Ok(())
    }

    /// Remove a favorite by ID
    pub fn remove(&mut self, id: &str) -> Result<Favorite> {
        self.reload_if_changed();
        let favorite = self
            .favorites
            .remove(id)
            .ok_or_else(|| AppError::Config(format!("Favorite with ID '{}' not found", id)))?;

        self.removed_here.insert(id.to_string());
        self.dirty = true;
        self.generation += 1;
        Ok(favorite)
    }

    /// Remove a favorite by URL
    pub fn remove_by_url(&mut self, url: &str) -> Result<Favorite> {
        let id = url_to_id(url);
        self.remove(&id)
    }

    /// Get a favorite by ID
    pub fn get(&self, id: &str) -> Option<&Favorite> {
        self.favorites.get(id)
    }

    /// Get a mutable favorite by ID
    pub fn get_mut(&mut self, id: &str) -> Option<&mut Favorite> {
        self.reload_if_changed();
        self.dirty = true; // Assume modification
        self.generation += 1;
        self.favorites.get_mut(id)
    }

    /// Get a favorite by URL (O(1) - just compute hash)
    pub fn get_by_url(&self, url: &str) -> Option<&Favorite> {
        let id = url_to_id(url);
        self.favorites.get(&id)
    }

    /// Find the favorite for a station about to be played
    ///
    /// Matches the stream URL first, then the provider's station ID, since
    /// providers may return a different (e.g. resolved) URL for the same
    /// station than the one saved in favorites.
    pub fn find_match(&self, url: &str, provider_id: Option<&str>) -> Option<&Favorite> {
        self.get_by_url(url).or_else(|| {
            let provider_id = provider_id.filter(|id| !id.is_empty())?;
            self.favorites
                .values()
                .find(|f| f.station.provider_id.as_deref() == Some(provider_id))
        })
    }

    /// Repair an old playback-star save (one bare stream, no directory id)
    /// when its station is played from the directory: the favorite whose
    /// address is exactly one of `station`'s streams takes the directory
    /// id and the streams it lacks. Its default, name, logo, place and
    /// stats stay, and nothing is removed.
    ///
    /// A favorite the user gave streams or audio details, one from
    /// another source, and a station that is a favorite already are left
    /// alone. Returns whether a favorite changed.
    pub fn adopt_directory(&mut self, station: &crate::data::types::Station, max: usize) -> bool {
        use crate::data::types::Stream;
        let Some(id) = station.provider_id.as_deref().filter(|id| !id.is_empty()) else {
            return false;
        };
        if station.provider != crate::providers::radiotrope::PROVIDER_ID {
            return false;
        }
        self.reload_if_changed();
        if self
            .favorites
            .values()
            .any(|f| f.station.provider_id.as_deref() == Some(id))
        {
            return false;
        }
        // The stream the directory play starts with first, then the others
        let bare = |fav: &Favorite, url: &str| {
            fav.station.provider == "manual"
                && fav.station.provider_id.is_none()
                && fav.station.streams == [Stream::new(url)]
        };
        let Some(key) = std::iter::once(station.url.as_str())
            .chain(station.streams.iter().map(|s| s.url.as_str()))
            .filter(|url| station.streams.iter().any(|s| s.url == *url))
            .map(|url| (url_to_id(url), url))
            .find(|(key, url)| self.favorites.get(key).is_some_and(|fav| bare(fav, url)))
            .map(|(key, _)| key)
        else {
            return false;
        };
        let Some(fav) = self.favorites.get_mut(&key) else {
            return false;
        };
        let saved = &mut fav.station;
        saved.provider.clone_from(&station.provider);
        saved.provider_id.clone_from(&station.provider_id);
        saved.merge_directory(station, max);
        self.dirty = true;
        self.generation += 1;
        true
    }

    /// Resolve the metadata for playing a station, favorites taking priority
    ///
    /// When the station is a favorite (see [`find_match`](Self::find_match)),
    /// its streams (the default the user chose, and the others as backups),
    /// name, logo and country are used, and the given values only fill in
    /// what the favorite lacks.
    pub fn resolve_play(&self, request: PlayMetadata) -> PlayMetadata {
        let Some(fav) = self.find_match(&request.url, request.provider_id.as_deref()) else {
            return request;
        };
        PlayMetadata {
            station: Some(Arc::new(fav.station.clone())),
            url: fav.url().to_string(),
            backups: fav.station.backups(),
            name: Some(fav.name().to_string()),
            logo_url: fav.station.logo_url.clone().or(request.logo_url),
            country: fav.station.country.clone().or(request.country),
            provider_id: fav.station.provider_id.clone().or(request.provider_id),
        }
    }

    /// Check if a URL is favorited (O(1))
    pub fn is_favorite(&self, url: &str) -> bool {
        let id = url_to_id(url);
        self.favorites.contains_key(&id)
    }

    /// Get ID for a URL (deterministic - just computes hash)
    pub fn get_id_for_url(&self, url: &str) -> String {
        url_to_id(url)
    }

    /// Update a favorite
    ///
    /// A favorite's id follows its default stream, so an update that
    /// changes that (a new address, or another stream picked as the
    /// default) moves the favorite, with its stats, to a new id. It fails,
    /// changing nothing, when another favorite has that address or the
    /// update leaves the favorite no stream.
    pub fn update(&mut self, id: &str, update: FavoriteUpdate) -> Result<()> {
        self.reload_if_changed();
        let not_found = || AppError::Config(format!("Favorite with ID '{}' not found", id));
        let current = self.favorites.get(id).ok_or_else(not_found)?;
        if update.streams.is_some() && update.new_url(&current.station).is_none() {
            return Err(AppError::Config("A station needs a stream URL".into()));
        }
        let new_id = update
            .new_url(&current.station)
            .map_or_else(|| id.to_string(), |url| url_to_id(&url));
        if new_id != id && self.favorites.contains_key(&new_id) {
            return Err(AppError::Config(format!(
                "A favorite with URL '{}' already exists",
                update.new_url(&current.station).unwrap_or_default()
            )));
        }

        let mut favorite = self.favorites.remove(id).ok_or_else(not_found)?;
        update.apply_to(&mut favorite);
        self.favorites.insert(favorite.id(), favorite);
        // The stats follow the favorite to its new id
        if new_id != id {
            if let Some(stats) = self.stats.remove(id) {
                self.stats.insert(new_id, stats);
                self.stats_dirty = true;
            }
        }

        self.dirty = true;
        self.generation += 1;
        Ok(())
    }

    /// Toggle favorite status for a URL
    /// Returns Some(id) if added, None if removed
    pub fn toggle(
        &mut self,
        name: &str,
        url: &str,
        logo_url: Option<&str>,
    ) -> Result<Option<String>> {
        self.reload_if_changed();
        let id = url_to_id(url);

        if self.favorites.contains_key(&id) {
            self.remove(&id)?;
            Ok(None)
        } else {
            let mut favorite = Favorite::new(name, url);
            if let Some(logo) = logo_url {
                favorite = favorite.with_logo(logo);
            }
            let id = favorite.id();
            self.add(favorite)?;
            Ok(Some(id))
        }
    }

    /// The favorites from the directory whose stored data is older than
    /// `after` (counted from when they were added, or last looked up), the
    /// one waiting longest first, `max` at most: each as its id and its
    /// directory id. See [`directory_checked`](Self::directory_checked).
    pub fn directory_checks_due(
        &self,
        now: u64,
        after: std::time::Duration,
        max: usize,
    ) -> Vec<(String, String)> {
        let mut due: Vec<(u64, String, String)> = self
            .favorites
            .iter()
            .filter_map(|(id, f)| {
                let directory_id = f.station.provider_id.as_deref().filter(|d| !d.is_empty())?;
                let last = f.checked_at.unwrap_or(0).max(f.added_at);
                // A time in the future (the clock was set back) is due
                let waited = now.checked_sub(last).is_none_or(|w| w >= after.as_secs());
                waited.then(|| (last, id.clone(), directory_id.to_string()))
            })
            .collect();
        due.sort();
        due.truncate(max);
        due.into_iter().map(|(_, id, d)| (id, d)).collect()
    }

    /// The directory was asked about the favorite `id` at `now` and
    /// answered `fresh`: what it says is taken in (see
    /// [`Station::merge_directory`]), with nothing of the favorite taken
    /// away. `None` is a station the directory no longer has: the favorite
    /// stays as it is, and plays for as long as its streams do. Either
    /// way it isn't asked about again for a while. (When the directory
    /// can't be reached, don't call this: the favorite stays due.)
    ///
    /// Returns whether the favorite's station changed; false too when
    /// there is no such favorite.
    pub fn directory_checked(
        &mut self,
        id: &str,
        fresh: Option<&crate::data::types::Station>,
        now: u64,
        max_streams: usize,
    ) -> bool {
        let Some(favorite) = self.favorites.get_mut(id) else {
            return false;
        };
        let changed = fresh.is_some_and(|fresh| {
            // Never another station's answer
            fresh.provider_id == favorite.station.provider_id
                && favorite.station.merge_directory(fresh, max_streams)
        });
        favorite.checked_at = Some(now);
        self.dirty = true;
        if changed {
            self.generation += 1;
        }
        changed
    }

    /// The directory was asked about the favorite `id` at `now` and
    /// answered that its station was merged into another, `survivor`:
    /// the favorite is from now on that station's (its directory id is
    /// the survivor's), and takes in what the directory says of it as in
    /// [`directory_checked`](Self::directory_checked). Nothing else of
    /// the favorite moves: its own id is its address's, so its name,
    /// streams, logo and play counts stay where they are.
    ///
    /// A survivor without an id, or of another provider, is no answer:
    /// the favorite is only marked as asked about.
    ///
    /// Returns whether the favorite's station changed.
    pub fn directory_merged(
        &mut self,
        id: &str,
        survivor: &crate::data::types::Station,
        now: u64,
        max_streams: usize,
    ) -> bool {
        let Some(favorite) = self.favorites.get_mut(id) else {
            return false;
        };
        let new_id = survivor.provider_id.as_deref().filter(|d| !d.is_empty());
        let changed = match new_id {
            Some(new_id) if survivor.provider == favorite.station.provider => {
                let moved = favorite.station.provider_id.as_deref() != Some(new_id);
                favorite.station.provider_id = Some(new_id.to_string());
                favorite.station.merge_directory(survivor, max_streams) || moved
            }
            _ => false,
        };
        favorite.checked_at = Some(now);
        self.dirty = true;
        if changed {
            self.generation += 1;
        }
        changed
    }

    /// Get all favorites
    pub fn all(&self) -> Vec<&Favorite> {
        self.favorites.values().collect()
    }

    /// Get all favorites sorted
    pub fn sorted(&self, sort: FavoriteSort) -> Vec<&Favorite> {
        let mut favorites: Vec<_> = self.favorites.values().collect();

        match sort {
            FavoriteSort::Manual => {
                favorites.sort_by_key(|f| f.sort_order);
            }
            FavoriteSort::Name => {
                favorites.sort_by_key(|f| f.name().to_lowercase());
            }
            FavoriteSort::RecentlyAdded => {
                favorites.sort_by_key(|f| std::cmp::Reverse(f.added_at));
            }
            FavoriteSort::RecentlyPlayed => {
                favorites.sort_by_key(|f| std::cmp::Reverse(self.stats(&f.id()).last_played));
            }
            FavoriteSort::MostPlayed => {
                favorites.sort_by_key(|f| std::cmp::Reverse(self.stats(&f.id()).play_count));
            }
            FavoriteSort::MostListened => {
                favorites
                    .sort_by_key(|f| std::cmp::Reverse(self.stats(&f.id()).total_listen_time_secs));
            }
        }

        favorites
    }

    /// Get filtered favorites
    pub fn filtered(&self, filter: &FavoriteFilter) -> Vec<&Favorite> {
        self.favorites
            .values()
            .filter(|f| filter.matches(f))
            .collect()
    }

    /// Get filtered and sorted favorites
    pub fn query(&self, filter: &FavoriteFilter, sort: FavoriteSort) -> Vec<&Favorite> {
        let mut favorites: Vec<_> = self.filtered(filter);

        match sort {
            FavoriteSort::Manual => {
                favorites.sort_by_key(|f| f.sort_order);
            }
            FavoriteSort::Name => {
                favorites.sort_by_key(|f| f.name().to_lowercase());
            }
            FavoriteSort::RecentlyAdded => {
                favorites.sort_by_key(|f| std::cmp::Reverse(f.added_at));
            }
            FavoriteSort::RecentlyPlayed => {
                favorites.sort_by_key(|f| std::cmp::Reverse(self.stats(&f.id()).last_played));
            }
            FavoriteSort::MostPlayed => {
                favorites.sort_by_key(|f| std::cmp::Reverse(self.stats(&f.id()).play_count));
            }
            FavoriteSort::MostListened => {
                favorites
                    .sort_by_key(|f| std::cmp::Reverse(self.stats(&f.id()).total_listen_time_secs));
            }
        }

        favorites
    }

    /// Get number of favorites
    pub fn count(&self) -> usize {
        self.favorites.len()
    }

    /// Check if empty
    pub fn is_empty(&self) -> bool {
        self.favorites.is_empty()
    }

    /// Get all unique genres across all favorites
    pub fn all_genres(&self) -> Vec<String> {
        let mut genres: Vec<_> = self
            .favorites
            .values()
            .flat_map(|f| f.station.genres.iter().cloned())
            .collect();
        genres.sort();
        genres.dedup();
        genres
    }

    /// Get all unique providers
    pub fn all_providers(&self) -> Vec<String> {
        let mut providers: Vec<_> = self
            .favorites
            .values()
            .map(|f| f.station.provider.clone())
            .collect();
        providers.sort();
        providers.dedup();
        providers
    }

    /// Get all unique countries
    pub fn all_countries(&self) -> Vec<String> {
        let mut countries: Vec<_> = self
            .favorites
            .values()
            .filter_map(|f| f.station.country.clone())
            .collect();
        countries.sort();
        countries.dedup();
        countries
    }

    /// Record a play session for a favorite
    pub fn record_play(&mut self, id: &str, duration_secs: u64) -> Result<()> {
        self.reload_if_changed();
        if !self.favorites.contains_key(id) {
            return Err(AppError::Config(format!(
                "Favorite with ID '{}' not found",
                id
            )));
        }
        self.stats
            .entry(id.to_string())
            .or_default()
            .record_play(duration_secs);
        self.stats_dirty = true;
        self.generation += 1;
        Ok(())
    }

    /// Record a play session by URL
    pub fn record_play_by_url(&mut self, url: &str, duration_secs: u64) -> Result<()> {
        self.reload_if_changed();
        let id = url_to_id(url);
        if self.favorites.contains_key(&id) {
            self.record_play(&id, duration_secs)
        } else {
            // Not a favorite, ignore
            Ok(())
        }
    }

    /// Add listening time to the favorite playing from `url`, if any
    ///
    /// Unlike [`record_play`](Self::record_play) this does not bump the
    /// generation: stats change every minute while playing, and a full
    /// favorites refresh would interrupt a drag in progress. Returns the
    /// updated favorite so the caller can refresh its row.
    pub fn add_listening(&mut self, url: &str, secs: u64, new_play: bool) -> Option<&Favorite> {
        self.reload_if_changed();
        let id = self.find_match(url, None)?.id();
        self.stats
            .entry(id.clone())
            .or_default()
            .add_listening(secs, new_play);
        self.stats_dirty = true;
        self.favorites.get(&id)
    }

    /// Clear the stats of a favorite
    pub fn reset_stats(&mut self, id: &str) -> Result<()> {
        self.reload_if_changed();
        if !self.favorites.contains_key(id) {
            return Err(AppError::Config(format!(
                "Favorite with ID '{}' not found",
                id
            )));
        }
        if self.stats.remove(id).is_some() {
            self.stats_dirty = true;
        }
        self.generation += 1;
        Ok(())
    }

    /// Take in a list of favorites from elsewhere, in its order. Stations
    /// match by stream URL, and only the first of a URL listed twice
    /// counts. Plays and listening time stay as they are here.
    ///
    /// With `preview` nothing changes; the outcome says what would. A list
    /// that changes something keeps the favorites as they were first, for
    /// [`undo_import`](Self::undo_import). Replace with more than `cap`
    /// stations is refused; Add stops at `cap` favorites.
    pub fn import_list(
        &mut self,
        mode: ImportMode,
        list: &[Favorite],
        cap: usize,
        preview: bool,
    ) -> Result<ImportOutcome> {
        self.reload_if_changed();
        let mut seen = std::collections::HashSet::new();
        let list: Vec<&Favorite> = list.iter().filter(|f| seen.insert(f.id())).collect();
        let mut outcome = ImportOutcome::default();
        let mut next = self.favorites.clone();

        match mode {
            ImportMode::Add => {
                let mut order = self
                    .favorites
                    .values()
                    .map(|f| f.sort_order)
                    .max()
                    .unwrap_or(-1);
                for fav in list {
                    let id = fav.id();
                    if next.contains_key(&id) {
                        outcome.kept += 1;
                    } else if next.len() >= cap {
                        outcome.over_cap += 1;
                    } else {
                        order += 1;
                        let mut fav = fav.clone();
                        fav.sort_order = order;
                        next.insert(id, fav);
                        outcome.added += 1;
                    }
                }
            }
            ImportMode::Replace => {
                if list.len() > cap {
                    return Err(AppError::Config(format!(
                        "The list has {} stations, but Favorites holds at most {cap}",
                        list.len()
                    )));
                }
                next.clear();
                for (i, fav) in list.iter().enumerate() {
                    let id = fav.id();
                    let mut fav = (*fav).clone();
                    fav.sort_order = i as i32;
                    match self.favorites.get(&id) {
                        Some(here) => {
                            // Added here when it was added here
                            fav.added_at = here.added_at;
                            if here.station == fav.station {
                                outcome.kept += 1;
                            } else {
                                outcome.updated += 1;
                            }
                        }
                        None => outcome.added += 1,
                    }
                    next.insert(id, fav);
                }
                outcome.removed = self
                    .favorites
                    .keys()
                    .filter(|id| !next.contains_key(*id))
                    .count();
                let order_of = |map: &HashMap<String, Favorite>| {
                    let mut both: Vec<(&i32, &String)> = map
                        .iter()
                        .filter(|(id, _)| {
                            self.favorites.contains_key(*id) && next.contains_key(*id)
                        })
                        .map(|(id, f)| (&f.sort_order, id))
                        .collect();
                    both.sort();
                    both.into_iter()
                        .map(|(_, id)| id.clone())
                        .collect::<Vec<_>>()
                };
                outcome.reordered = order_of(&self.favorites) != order_of(&next);
            }
        }

        if preview || !outcome.changes() {
            return Ok(outcome);
        }
        if let Some(path) = self.before_import_path() {
            let file = FavoritesFile {
                version: FAVORITES_VERSION,
                favorites: self.favorites.values().cloned().collect(),
            };
            storage::save_to(&path, &file)?;
        }
        self.favorites = next;
        self.dirty = true;
        self.generation += 1;
        Ok(outcome)
    }

    /// Write the favorites to `path` for another computer: the stations in
    /// their order, without plays or listening time. Returns how many.
    pub fn export_to(&self, path: &Path) -> Result<usize> {
        let mut favorites: Vec<Favorite> = self
            .sorted(FavoriteSort::Manual)
            .into_iter()
            .cloned()
            .collect();
        for (i, fav) in favorites.iter_mut().enumerate() {
            fav.sort_order = i as i32;
        }
        let count = favorites.len();
        let file = FavoritesFile {
            version: FAVORITES_VERSION,
            favorites,
        };
        let text = serde_json::to_string_pretty(&file)
            .map_err(|e| AppError::Config(format!("Can't save the favorites: {e}")))?;
        std::fs::write(path, text).map_err(|e| {
            AppError::Config(format!(
                "Can't save the file: {}. Try another folder.",
                io_reason(&e)
            ))
        })?;
        Ok(count)
    }

    /// Where the favorites from before the last list taken in are kept
    fn before_import_path(&self) -> Option<PathBuf> {
        self.path
            .as_deref()
            .map(|p| p.with_file_name(BEFORE_IMPORT_FILE))
    }

    /// Whether [`undo_import`](Self::undo_import) has a list to put back
    pub fn can_undo_import(&self) -> bool {
        self.before_import_path().is_some_and(|p| p.is_file())
    }

    /// Put back the favorites as they were before the last list taken in
    /// (changes made since are lost). Returns how many there are now.
    pub fn undo_import(&mut self) -> Result<usize> {
        self.reload_if_changed();
        let path = self
            .before_import_path()
            .filter(|p| p.is_file())
            .ok_or_else(|| AppError::Config("There is no import to undo".into()))?;
        let file = storage::parse_file::<StoredFavoritesFile>(&path)?
            .ok_or_else(|| AppError::Config("There is no import to undo".into()))?;
        self.favorites = read_entries(file, &path);
        self.dirty = true;
        self.generation += 1;
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(storage::backup_path(&path));
        Ok(self.favorites.len())
    }

    /// Move a favorite to the start or the end of the manual order
    pub fn move_to_edge(&mut self, id: &str, to_top: bool) -> Result<()> {
        self.reload_if_changed();
        let mut ids: Vec<String> = self
            .sorted(FavoriteSort::Manual)
            .iter()
            .map(|f| f.id())
            .filter(|i| i != id)
            .collect();
        if !self.favorites.contains_key(id) {
            return Err(AppError::Config(format!(
                "Favorite with ID '{}' not found",
                id
            )));
        }
        if to_top {
            ids.insert(0, id.to_string());
        } else {
            ids.push(id.to_string());
        }
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        self.reorder(&refs)
    }

    /// Reorder favorites (set sort_order based on provided ID order)
    pub fn reorder(&mut self, ids: &[&str]) -> Result<()> {
        self.reload_if_changed();
        for (i, id) in ids.iter().enumerate() {
            if let Some(favorite) = self.favorites.get_mut(*id) {
                favorite.sort_order = i as i32;
            }
        }
        self.dirty = true;
        self.generation += 1;
        Ok(())
    }

    /// Import favorites from another manager (merge)
    pub fn import(&mut self, other: &FavoritesManager) -> (usize, usize) {
        self.reload_if_changed();
        let mut added = 0;
        let mut skipped = 0;

        for favorite in other.favorites.values() {
            let id = favorite.id();
            // ID is derived from URL, so same URL = same ID
            use std::collections::hash_map::Entry;
            match self.favorites.entry(id) {
                Entry::Occupied(_) => {
                    skipped += 1;
                }
                Entry::Vacant(entry) => {
                    entry.insert(favorite.clone());
                    added += 1;
                }
            }
        }

        if added > 0 {
            self.dirty = true;
            self.generation += 1;
        }

        (added, skipped)
    }
}

impl Default for FavoritesManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Why a file couldn't be read or written, in plain words: "permission
/// denied", without the system's "(os error 13)"
fn io_reason(e: &std::io::Error) -> String {
    let text = e.to_string();
    let text = match text.rfind(" (os error ") {
        Some(at) => &text[..at],
        None => &text,
    };
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The favorites in a file another computer exported (or its own
/// favorites.json), in their order. Entries that can't be read are left out.
pub fn read_list(path: &Path) -> Result<Vec<Favorite>> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| AppError::Config(format!("Can't read the file: {}", io_reason(&e))))?;
    let file: StoredFavoritesFile = serde_json::from_str(&text).map_err(|_| {
        AppError::Config(
            "This isn't a Radiotrope favorites file. Pick a file made with Export Favorites."
                .into(),
        )
    })?;
    let mut list: Vec<Favorite> = file
        .favorites
        .into_iter()
        .filter_map(|entry| serde_json::from_value::<Favorite>(entry).ok())
        .collect();
    list.sort_by_key(|f| f.sort_order);
    Ok(list)
}

/// The stats file that goes with the favorites file at `path`
fn stats_path_for(path: &Path) -> PathBuf {
    path.with_file_name(STATS_FILE)
}

/// Remove what nobody reads again from the favorites folder `dir`: what
/// [`storage::tidy_folder`] removes, and [`BEFORE_IMPORT_FILE`] (with its
/// backup) once it is 30 days old. `now` is the current time.
pub fn tidy_folder(dir: &Path, now: SystemTime) -> usize {
    let mut removed = storage::tidy_folder(dir, now);
    let before_import = dir.join(BEFORE_IMPORT_FILE);
    let age = std::fs::metadata(&before_import)
        .and_then(|m| m.modified())
        .map(|m| now.duration_since(m).unwrap_or_default());
    if age.is_ok_and(|age| age > BEFORE_IMPORT_KEPT) {
        for path in [storage::backup_path(&before_import), before_import] {
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// Take the favorites folder's lock for a save. `None` when the file
/// system can't lock files (some network shares and FUSE mounts): the save
/// goes ahead without it, and the merge on save still keeps what another
/// player saved meanwhile.
fn lock_for_save(path: &Path) -> Result<Option<File>> {
    // Keep the lock file in place across saves. The data files are replaced
    // on rename, and even custom favorites filenames share stats in a folder.
    let path = path.with_file_name("favorites.json.lock");
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        storage::create_dir_if_needed(parent)?;
    }
    let lock = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
    {
        Ok(lock) => lock,
        // A folder that can't hold the lock file can't hold the save either:
        // the write says why
        Err(e) => {
            no_lock_here(&path, &e);
            return Ok(None);
        }
    };
    wait_for_lock(lock, &path, File::try_lock)
}

/// Lock `lock` with `try_lock`, waiting up to 3 s while another process
/// holds it
fn wait_for_lock(
    lock: File,
    path: &Path,
    mut try_lock: impl FnMut(&File) -> std::result::Result<(), TryLockError>,
) -> Result<Option<File>> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match try_lock(&lock) {
            Ok(()) => return Ok(Some(lock)),
            Err(TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(AppError::Config(format!(
                        "Timed out waiting for favorites lock {}",
                        path.display()
                    )));
                }
                std::thread::sleep(remaining.min(Duration::from_millis(25)));
            }
            Err(TryLockError::Error(e)) => {
                no_lock_here(path, &e);
                return Ok(None);
            }
        }
    }
}

/// Log, once per run, that favorites are saved without the lock
fn no_lock_here(path: &Path, e: &std::io::Error) {
    static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!(
            "Favorites: can't lock {}, saving without the lock: {e}",
            path.display()
        );
    }
}

/// The favorites in a file read from `path`, by ID
fn read_entries(file: StoredFavoritesFile, path: &Path) -> HashMap<String, Favorite> {
    if file.version > FAVORITES_VERSION {
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            eprintln!(
                "Favorites: {} was saved by a newer Radiotrope (version {}, this one writes {}); \
                 what this one doesn't know is dropped when it saves",
                path.display(),
                file.version,
                FAVORITES_VERSION
            );
        }
    }
    let mut favorites = HashMap::new();
    let mut skipped = 0;
    for entry in file.favorites {
        match serde_json::from_value::<Favorite>(entry) {
            Ok(favorite) => {
                favorites.insert(favorite.id(), favorite);
            }
            Err(e) => {
                eprintln!("Favorites: skipping an entry that can't be read: {e}");
                skipped += 1;
            }
        }
    }
    // The next save drops the entries skipped here, so keep the
    // file as it was for recovery by hand
    if skipped > 0 {
        storage::keep_copy(path);
    }
    favorites
}

#[cfg(test)]
mod tests {
    use super::*;

    mod directory_checks {
        use super::*;
        use crate::data::types::Stream;
        use std::time::Duration;

        const DAY: u64 = 24 * 3600;
        const MONTH: Duration = Duration::from_secs(30 * DAY);
        const NOW: u64 = 2_000_000_000;

        fn from_directory(name: &str, url: &str, id: &str, added: u64) -> Favorite {
            let mut favorite = Favorite::from_station(
                Station::new(name, url).with_provider("radiotrope", Some(id.to_string())),
            );
            favorite.added_at = added;
            favorite
        }

        #[test]
        fn only_directory_favorites_a_month_old_are_due_the_oldest_first() {
            let mut favorites = FavoritesManager::new();
            let old = from_directory("Old", "http://old/1", "st_old", NOW - 40 * DAY);
            let older = from_directory("Older", "http://older/1", "st_older", NOW - 90 * DAY);
            let new = from_directory("New", "http://new/1", "st_new", NOW - 29 * DAY);
            let mut checked = from_directory("Checked", "http://chk/1", "st_chk", NOW - 90 * DAY);
            checked.checked_at = Some(NOW - DAY);
            let mut custom = Favorite::new("Custom", "http://custom/1");
            custom.added_at = NOW - 400 * DAY;
            let (old_id, older_id) = (old.id(), older.id());
            for favorite in [old, older, new, checked, custom] {
                favorites.add(favorite).unwrap();
            }
            assert_eq!(
                favorites.directory_checks_due(NOW, MONTH, 10),
                vec![
                    (older_id.clone(), "st_older".to_string()),
                    (old_id, "st_old".to_string())
                ]
            );
            assert_eq!(
                favorites.directory_checks_due(NOW, MONTH, 1),
                vec![(older_id, "st_older".to_string())]
            );
        }

        #[test]
        fn a_check_adds_the_directorys_new_streams_and_takes_nothing_away() {
            let mut favorites = FavoritesManager::new();
            // The user renamed it, made the 64 kbps stream the default
            // and added a stream of their own
            let mut favorite =
                from_directory("My Jazz", "http://jazz/64", "st_jazz", NOW - 40 * DAY);
            favorite.station.set_streams(
                vec![
                    Stream::new("http://jazz/128"),
                    Stream::new("http://jazz/64"),
                    Stream::new("http://mine/jazz"),
                ],
                "http://jazz/64",
            );
            favorite.station.logo_url = Some("http://mine/logo.png".into());
            let id = favorite.id();
            favorites.add(favorite).unwrap();

            // The directory moved the 128 kbps stream and renamed the station
            let fresh = Station::new("Jazz FM", "http://new.jazz/128")
                .with_streams(vec![
                    Stream::new("http://new.jazz/128")
                        .with_audio_info(Some("AAC".into()), Some(128)),
                    Stream::new("http://jazz/64").with_audio_info(Some("MP3".into()), Some(64)),
                ])
                .with_provider("radiotrope", Some("st_jazz".into()))
                .with_logo("https://assets.example/st_jazz.webp?v=2")
                .with_homepage("https://jazz.example");
            assert!(favorites.directory_checked(&id, Some(&fresh), NOW, 12));

            let favorite = favorites.get(&id).expect("the id didn't move");
            assert_eq!(favorite.name(), "My Jazz");
            assert_eq!(favorite.url(), "http://jazz/64");
            assert_eq!(
                favorite.station.logo_url.as_deref(),
                Some("http://mine/logo.png")
            );
            assert_eq!(
                favorite.station.homepage.as_deref(),
                Some("https://jazz.example")
            );
            let urls: Vec<&str> = favorite
                .station
                .streams
                .iter()
                .map(|s| s.url.as_str())
                .collect();
            assert_eq!(
                urls,
                [
                    "http://jazz/128",
                    "http://jazz/64",
                    "http://mine/jazz",
                    "http://new.jazz/128"
                ]
            );
            // What the directory knows of a stream both have
            assert_eq!(favorite.station.bitrate, Some(64));
            assert_eq!(favorite.checked_at, Some(NOW));
            assert!(favorites.is_dirty());
            assert!(favorites.directory_checks_due(NOW, MONTH, 10).is_empty());
        }

        #[test]
        fn a_retired_station_or_another_stations_answer_changes_nothing() {
            let mut favorites = FavoritesManager::new();
            let favorite = from_directory("Gone FM", "http://gone/1", "st_gone", NOW - 40 * DAY);
            let (id, before) = (favorite.id(), favorite.station.clone());
            favorites.add(favorite).unwrap();

            // The directory no longer has it: it stays, and isn't asked
            // about again tomorrow
            assert!(!favorites.directory_checked(&id, None, NOW, 12));
            assert_eq!(favorites.get(&id).unwrap().station, before);
            assert!(favorites.directory_checks_due(NOW, MONTH, 10).is_empty());

            let other = Station::new("Other", "http://other/1")
                .with_provider("radiotrope", Some("st_other".into()));
            assert!(!favorites.directory_checked(&id, Some(&other), NOW, 12));
            assert_eq!(favorites.get(&id).unwrap().station, before);
            assert!(!favorites.directory_checked("no-such-id", Some(&other), NOW, 12));
        }

        /// The directory merged a favorite's station into another: the
        /// favorite follows it, and loses nothing
        #[test]
        fn a_merged_station_gives_the_favorite_its_new_directory_id() {
            let mut favorites = FavoritesManager::new();
            let mut favorite = from_directory("My Rock", "http://rock/1", "st_old", NOW - 40 * DAY);
            favorite.station.logo_url = Some("http://mine/logo.png".into());
            let id = favorite.id();
            favorites.add(favorite).unwrap();

            let survivor = Station::new("Rock FM", "http://rock.new/1")
                .with_streams(vec![
                    Stream::new("http://rock.new/1"),
                    Stream::new("http://rock/1"),
                ])
                .with_provider("radiotrope", Some("st_new".into()))
                .with_logo("https://assets.example/st_new.webp?v=1");
            assert!(favorites.directory_merged(&id, &survivor, NOW, 12));

            let favorite = favorites
                .get(&id)
                .expect("the favorite's own id didn't move");
            assert_eq!(favorite.station.provider_id.as_deref(), Some("st_new"));
            assert_eq!(favorite.name(), "My Rock");
            assert_eq!(favorite.url(), "http://rock/1");
            assert_eq!(
                favorite.station.logo_url.as_deref(),
                Some("http://mine/logo.png")
            );
            let urls: Vec<&str> = favorite
                .station
                .streams
                .iter()
                .map(|s| s.url.as_str())
                .collect();
            assert_eq!(urls, ["http://rock/1", "http://rock.new/1"]);
            assert_eq!(favorite.checked_at, Some(NOW));
            assert!(favorites.directory_checks_due(NOW, MONTH, 10).is_empty());
            // The next check asks about the new id, and finds it as usual
            assert_eq!(
                favorites.directory_checks_due(NOW + 31 * DAY, MONTH, 10),
                vec![(id.clone(), "st_new".to_string())]
            );
            assert!(!favorites.directory_checked(&id, Some(&survivor), NOW, 12));

            // A survivor that can't be told, or of another provider, moves
            // nothing
            let before = favorites.get(&id).unwrap().station.clone();
            let nameless = Station::new("X", "http://x/1").with_provider("radiotrope", None);
            assert!(!favorites.directory_merged(&id, &nameless, NOW, 12));
            let foreign =
                Station::new("X", "http://x/1").with_provider("elsewhere", Some("st_x".into()));
            assert!(!favorites.directory_merged(&id, &foreign, NOW, 12));
            assert_eq!(favorites.get(&id).unwrap().station, before);
            assert!(!favorites.directory_merged("no-such-id", &survivor, NOW, 12));
        }

        #[test]
        fn no_more_streams_are_added_than_a_station_may_have() {
            let mut station = Station::new("A", "http://a/0");
            let fresh = Station::new("A", "http://a/1").with_streams(
                (1..=5)
                    .map(|i| Stream::new(format!("http://a/{i}")))
                    .collect(),
            );
            assert!(station.merge_directory(&fresh, 3));
            assert_eq!(station.streams.len(), 3);
            assert_eq!(station.url, "http://a/0");
            // Nothing new the second time
            assert!(!station.merge_directory(&fresh, 3));
        }

        #[test]
        fn the_check_time_is_saved_and_read_back() {
            let path = temp_path();
            let mut favorites = FavoritesManager::new();
            let favorite = from_directory("Kept", "http://kept/1", "st_kept", NOW - 40 * DAY);
            let id = favorite.id();
            favorites.add(favorite).unwrap();
            favorites.directory_checked(&id, None, NOW, 12);
            favorites.save_to(&path).unwrap();
            let read = FavoritesManager::load_from(&path).unwrap();
            assert_eq!(read.get(&id).unwrap().checked_at, Some(NOW));
            let _ = fs::remove_file(&path);
        }
    }

    use crate::data::types::Station;
    use std::collections::HashSet;
    use std::env::temp_dir;
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    static TEST_COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_path() -> std::path::PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        // A folder each, since the stats file sits next to the favorites
        let dir = temp_dir().join(format!("radiotrope_fav_test_{}_{}", std::process::id(), id));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join(FAVORITES_FILE)
    }

    fn empty_manager() -> FavoritesManager {
        FavoritesManager::new()
    }

    #[test]
    fn test_file_errors_read_plainly() {
        let missing = temp_path().with_file_name("nothing-here.json");
        let e = read_list(&missing).unwrap_err().to_string();
        assert!(e.starts_with("Can't read the file: "), "{e}");
        assert!(!e.contains("os error"), "{e}");

        let not_ours = temp_path();
        fs::write(&not_ours, "<html></html>").unwrap();
        assert_eq!(
            read_list(&not_ours).unwrap_err().to_string(),
            "This isn't a Radiotrope favorites file. Pick a file made with Export Favorites."
        );
    }

    #[test]
    fn test_io_reason_drops_the_os_code() {
        let e = std::io::Error::from_raw_os_error(2);
        assert!(!io_reason(&e).contains("os error"), "{}", io_reason(&e));
        assert!(io_reason(&e).starts_with(char::is_lowercase));
    }

    #[test]
    fn test_reset_stats() {
        let mut manager = FavoritesManager::new();
        manager.add(Favorite::new("A", "http://a.test")).unwrap();
        manager.add_listening("http://a.test", 90, true).unwrap();
        let id = manager.get_by_url("http://a.test").unwrap().id();
        let generation = manager.generation();

        manager.reset_stats(&id).unwrap();
        assert!(manager.stats(&id).is_empty());
        assert!(manager.generation() > generation);
        assert!(manager.reset_stats("missing").is_err());

        // Still listening after the reset: counts as a play again
        manager.add_listening("http://a.test", 60, false).unwrap();
        assert_eq!(manager.stats(&id).play_count, 1);
    }

    #[test]
    fn test_add_listening_counts_one_play_per_session() {
        let mut manager = empty_manager();
        manager.add(Favorite::new("A", "http://a.test")).unwrap();
        let gen = manager.generation();

        manager.add_listening("http://a.test", 60, true).unwrap();
        manager.add_listening("http://a.test", 60, false).unwrap();
        let stats = manager.stats(&url_to_id("http://a.test"));
        assert_eq!(stats.play_count, 1);
        assert_eq!(stats.total_listen_time_secs, 120);
        assert!(stats.last_played.is_some());
        assert!(manager.is_dirty());
        // No full refresh while listening
        assert_eq!(manager.generation(), gen);

        assert!(manager
            .add_listening("http://other.test", 60, true)
            .is_none());
    }

    #[test]
    fn test_move_to_edge() {
        let mut manager = empty_manager();
        for (i, url) in ["http://a.test", "http://b.test", "http://c.test"]
            .iter()
            .enumerate()
        {
            let mut fav = Favorite::new(format!("S{i}"), *url);
            fav.sort_order = i as i32;
            manager.add(fav).unwrap();
        }
        let names = |m: &FavoritesManager| -> Vec<String> {
            m.sorted(FavoriteSort::Manual)
                .iter()
                .map(|f| f.name().to_string())
                .collect()
        };
        let c = url_to_id("http://c.test");
        manager.move_to_edge(&c, true).unwrap();
        assert_eq!(names(&manager), ["S2", "S0", "S1"]);
        manager.move_to_edge(&c, false).unwrap();
        assert_eq!(names(&manager), ["S0", "S1", "S2"]);
        assert!(manager.move_to_edge("missing", true).is_err());
    }

    #[test]
    fn test_url_to_id_deterministic() {
        let url = "http://test.com/stream";
        let id1 = url_to_id(url);
        let id2 = url_to_id(url);
        assert_eq!(id1, id2);
    }

    #[test]
    fn test_add_and_get() {
        let mut manager = empty_manager();

        let fav = Favorite::new("Test Radio", "http://test.com/stream");
        let id = fav.id();

        manager.add(fav).unwrap();

        assert!(manager.get(&id).is_some());
        assert!(manager.is_favorite("http://test.com/stream"));
    }

    #[test]
    fn test_duplicate_url() {
        let mut manager = empty_manager();

        manager
            .add(Favorite::new("Test 1", "http://test.com"))
            .unwrap();
        let result = manager.add(Favorite::new("Test 2", "http://test.com"));

        assert!(result.is_err());
    }

    #[test]
    fn test_toggle() {
        let mut manager = empty_manager();

        // Toggle on
        let result = manager.toggle("Test", "http://test.com", None).unwrap();
        assert!(result.is_some());
        assert!(manager.is_favorite("http://test.com"));

        // Toggle off
        let result = manager.toggle("Test", "http://test.com", None).unwrap();
        assert!(result.is_none());
        assert!(!manager.is_favorite("http://test.com"));
    }

    #[test]
    fn test_get_by_url() {
        let mut manager = empty_manager();

        manager
            .add(Favorite::new("Test Radio", "http://test.com"))
            .unwrap();

        let fav = manager.get_by_url("http://test.com");
        assert!(fav.is_some());
        assert_eq!(fav.unwrap().name(), "Test Radio");

        let not_found = manager.get_by_url("http://other.com");
        assert!(not_found.is_none());
    }

    #[test]
    fn test_update() {
        let mut manager = empty_manager();

        let fav = Favorite::new("Old Name", "http://test.com");
        let id = fav.id();
        manager.add(fav).unwrap();

        manager
            .update(&id, FavoriteUpdate::new().name("New Name"))
            .unwrap();

        assert_eq!(manager.get(&id).unwrap().name(), "New Name");
    }

    #[test]
    fn test_sorting() {
        let mut manager = empty_manager();

        manager
            .add(Favorite::new("Zebra Radio", "http://zebra.com"))
            .unwrap();
        manager
            .add(Favorite::new("Apple Radio", "http://apple.com"))
            .unwrap();
        for _ in 0..5 {
            manager.record_play_by_url("http://zebra.com", 60).unwrap();
        }
        for _ in 0..10 {
            manager.record_play_by_url("http://apple.com", 60).unwrap();
        }

        // By name
        let sorted = manager.sorted(FavoriteSort::Name);
        assert_eq!(sorted[0].name(), "Apple Radio");

        // By play count
        let sorted = manager.sorted(FavoriteSort::MostPlayed);
        assert_eq!(sorted[0].name(), "Apple Radio"); // 10 plays
    }

    #[test]
    fn test_filter() {
        let mut manager = empty_manager();

        let mut fav1 = Favorite::new("Rock Station", "http://rock.fm");
        fav1.station.genres.insert("rock".to_string());

        let fav2 = Favorite::new("Jazz Station", "http://jazz.fm");

        manager.add(fav1).unwrap();
        manager.add(fav2).unwrap();

        let filter = FavoriteFilter::new().genre("rock");
        let filtered = manager.filtered(&filter);

        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name(), "Rock Station");
    }

    #[test]
    fn test_dirty_flag() {
        let mut manager = empty_manager();
        assert!(!manager.is_dirty());

        manager
            .add(Favorite::new("Test", "http://test.com"))
            .unwrap();
        assert!(manager.is_dirty());
    }

    // =========================================================================
    // Persistence tests
    // =========================================================================

    #[test]
    fn test_save_and_load_roundtrip() {
        let path = temp_path();

        // Create and save
        {
            let mut manager = FavoritesManager::new();
            manager
                .add(Favorite::new("Station 1", "http://station1.com"))
                .unwrap();
            manager
                .add(Favorite::new("Station 2", "http://station2.com"))
                .unwrap();
            manager.save_to(&path).unwrap();
        }

        // Load and verify
        {
            let manager = FavoritesManager::load_from(&path).unwrap();
            assert_eq!(manager.count(), 2);
            assert!(manager.is_favorite("http://station1.com"));
            assert!(manager.is_favorite("http://station2.com"));
            assert_eq!(
                manager.get_by_url("http://station1.com").unwrap().name(),
                "Station 1"
            );
        }

        // Cleanup
        remove_files(&path);
    }

    #[test]
    fn one_damaged_favorite_does_not_cost_the_others() {
        let path = temp_path();
        // The second entry lacks `added_at`
        fs::write(
            &path,
            r#"{"version": 1, "favorites": [
                {"name": "Good", "url": "http://good.test", "added_at": 1},
                {"name": "Bad", "url": "http://bad.test"}
            ]}"#,
        )
        .unwrap();

        let manager = FavoritesManager::load_from(&path).unwrap();
        assert_eq!(manager.count(), 1);
        assert!(manager.is_favorite("http://good.test"));

        // The file as it was is kept, since the next save drops the bad entry
        let dir = path.parent().unwrap();
        let prefix = format!("{}.bad-", path.file_name().unwrap().to_string_lossy());
        let copies: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            .map(|e| e.path())
            .collect();
        assert_eq!(copies.len(), 1);
        assert!(fs::read_to_string(&copies[0])
            .unwrap()
            .contains("http://bad.test"));

        for copy in copies {
            let _ = fs::remove_file(copy);
        }
        remove_files(&path);
    }

    #[test]
    fn test_load_nonexistent_file() {
        let path = temp_path();
        let manager = FavoritesManager::load_from(&path).unwrap();
        assert!(manager.is_empty());
    }

    #[test]
    fn test_save_skips_when_not_dirty() {
        let path = temp_path();

        let mut manager = FavoritesManager::new();
        // Not dirty, should not create file
        manager.save_to(&path).unwrap();
        assert!(!path.exists());

        // Make dirty
        manager
            .add(Favorite::new("Test", "http://test.com"))
            .unwrap();
        manager.save_to(&path).unwrap();
        assert!(path.exists());

        remove_files(&path);
    }

    #[test]
    fn test_force_save() {
        let path = temp_path();

        let mut manager = FavoritesManager::new();
        manager
            .add(Favorite::new("Test", "http://test.com"))
            .unwrap();
        manager.save_to(&path).unwrap(); // Clear dirty flag

        assert!(!manager.is_dirty());

        // Modify file externally wouldn't be detected, but force_save should work
        manager.force_save_to(&path).unwrap();
        assert!(!manager.is_dirty());

        remove_files(&path);
    }

    #[test]
    fn test_persistence_preserves_all_fields() {
        let path = temp_path();

        let url = "http://test.com/stream";

        // Create with all fields populated
        {
            let mut manager = FavoritesManager::new();
            let mut fav = Favorite::new("Full Station", url)
                .with_logo("http://logo.com/img.png")
                .with_provider("radio-browser", Some("uuid-123".to_string()))
                .with_metadata(
                    Some("US".to_string()),
                    Some("English".to_string()),
                    std::collections::HashSet::from(["rock".to_string(), "pop".to_string()]),
                )
                .with_audio_info(Some("MP3".to_string()), Some(320));

            fav.station.homepage = Some("http://station.com".to_string());

            let id = fav.id();
            manager.add(fav).unwrap();
            manager.record_play(&id, 3600).unwrap();
            // Set sort_order after add (add() auto-assigns order)
            manager.get_mut(&id).unwrap().sort_order = 5;
            manager.save_to(&path).unwrap();
        }

        // Load and verify all fields
        {
            let manager = FavoritesManager::load_from(&path).unwrap();
            let fav = manager.get_by_url(url).unwrap();

            assert_eq!(fav.name(), "Full Station");
            assert_eq!(
                fav.station.logo_url,
                Some("http://logo.com/img.png".to_string())
            );
            assert_eq!(fav.station.provider, "radio-browser");
            assert_eq!(fav.station.provider_id, Some("uuid-123".to_string()));
            assert_eq!(fav.station.country, Some("US".to_string()));
            assert_eq!(fav.station.language, Some("English".to_string()));
            assert!(fav.station.genres.contains("rock"));
            assert!(fav.station.genres.contains("pop"));
            assert_eq!(fav.station.codec, Some("MP3".to_string()));
            assert_eq!(fav.station.bitrate, Some(320));
            assert_eq!(fav.station.homepage, Some("http://station.com".to_string()));
            let stats = manager.stats(&fav.id());
            assert_eq!(stats.play_count, 1);
            assert_eq!(stats.total_listen_time_secs, 3600);
            assert_eq!(fav.sort_order, 5);
        }

        remove_files(&path);
    }

    #[test]
    fn test_modify_and_save() {
        let path = temp_path();
        let url = "http://test.com";

        // Create initial
        {
            let mut manager = FavoritesManager::new();
            manager.add(Favorite::new("Original", url)).unwrap();
            manager.save_to(&path).unwrap();
        }

        // Load, modify, save
        {
            let mut manager = FavoritesManager::load_from(&path).unwrap();
            let id = manager.get_id_for_url(url);
            manager
                .update(&id, FavoriteUpdate::new().name("Modified"))
                .unwrap();
            manager.save_to(&path).unwrap();
        }

        // Verify modification persisted
        {
            let manager = FavoritesManager::load_from(&path).unwrap();
            assert_eq!(manager.get_by_url(url).unwrap().name(), "Modified");
        }

        remove_files(&path);
    }

    #[test]
    fn test_remove_and_save() {
        let path = temp_path();

        // Create with two favorites
        {
            let mut manager = FavoritesManager::new();
            manager
                .add(Favorite::new("Keep", "http://keep.com"))
                .unwrap();
            manager
                .add(Favorite::new("Remove", "http://remove.com"))
                .unwrap();
            manager.save_to(&path).unwrap();
        }

        // Load, remove one, save
        {
            let mut manager = FavoritesManager::load_from(&path).unwrap();
            manager.remove_by_url("http://remove.com").unwrap();
            manager.save_to(&path).unwrap();
        }

        // Verify removal persisted
        {
            let manager = FavoritesManager::load_from(&path).unwrap();
            assert_eq!(manager.count(), 1);
            assert!(manager.is_favorite("http://keep.com"));
            assert!(!manager.is_favorite("http://remove.com"));
        }

        remove_files(&path);
    }

    #[test]
    fn a_removed_favorite_keeps_its_old_stats_for_undo_until_the_next_start() {
        let path = temp_path();
        let old = "http://old.test";
        let id = url_to_id(old);
        let long_ago = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - ORPHAN_STATS_SECS
            - 24 * 60 * 60;

        let mut manager = FavoritesManager::new();
        manager.add(Favorite::new("Old", old)).unwrap();
        manager
            .add(Favorite::new("Other", "http://other.test"))
            .unwrap();
        manager.add_listening(old, 600, true).unwrap();
        manager.stats.get_mut(&id).unwrap().last_played = Some(long_ago);
        manager.save_to(&path).unwrap();

        // Removed, and the stats are saved again (the other one plays), in
        // one go and in two halves
        let removed = manager.remove(&id).unwrap();
        manager.save_to(&path).unwrap();
        manager
            .add_listening("http://other.test", 60, true)
            .unwrap();
        manager.save_to(&path).unwrap();
        manager
            .add_listening("http://other.test", 60, false)
            .unwrap();
        let done = manager.begin_save_to(&path).unwrap().write();
        manager.finish_save(done).unwrap();
        assert_eq!(manager.stats(&id).total_listen_time_secs, 600);

        // Undo: back with its stats, here and in the file
        manager.add(removed).unwrap();
        manager.save_to(&path).unwrap();
        assert_eq!(manager.stats(&id).play_count, 1);
        let saved = FavoritesManager::load_from(&path).unwrap();
        assert_eq!(saved.stats(&id).total_listen_time_secs, 600);
        assert_eq!(saved.stats(&id).last_played, Some(long_ago));

        // Removed and never put back: gone at a save after the next start
        manager.remove(&id).unwrap();
        manager
            .add_listening("http://other.test", 60, false)
            .unwrap();
        manager.save_to(&path).unwrap();
        assert!(!manager.stats(&id).is_empty());
        let mut restarted = FavoritesManager::load_from(&path).unwrap();
        assert!(!restarted.stats(&id).is_empty());
        restarted
            .add_listening("http://other.test", 60, true)
            .unwrap();
        restarted.save_to(&path).unwrap();
        assert!(restarted.stats(&id).is_empty());
        assert!(FavoritesManager::load_from(&path)
            .unwrap()
            .stats(&id)
            .is_empty());

        remove_files(&path);
    }

    // =========================================================================
    // Play metadata resolution
    // =========================================================================

    fn manager_with_favorite() -> FavoritesManager {
        let mut manager = empty_manager();
        let fav = Favorite::new("My Station", "http://fav.example/stream")
            .with_provider("radio-browser", Some("uuid-1".to_string()))
            .with_logo("http://fav.example/logo.png")
            .with_metadata(Some("Greece".to_string()), None, HashSet::new());
        manager.add(fav).unwrap();
        manager
    }

    #[test]
    fn test_find_match_by_url() {
        let manager = manager_with_favorite();
        assert!(manager
            .find_match("http://fav.example/stream", None)
            .is_some());
    }

    #[test]
    fn test_find_match_by_provider_id() {
        let manager = manager_with_favorite();
        let fav = manager
            .find_match("http://resolved.example/other", Some("uuid-1"))
            .unwrap();
        assert_eq!(fav.url(), "http://fav.example/stream");
    }

    #[test]
    fn test_find_match_none() {
        let manager = manager_with_favorite();
        assert!(manager.find_match("http://other/stream", None).is_none());
        assert!(manager
            .find_match("http://other/stream", Some("uuid-2"))
            .is_none());
        assert!(manager
            .find_match("http://other/stream", Some(""))
            .is_none());
    }

    fn stream_urls(fav: &Favorite) -> Vec<&str> {
        fav.station.streams.iter().map(|s| s.url.as_str()).collect()
    }

    fn manager_with_three_streams() -> (FavoritesManager, String) {
        use crate::data::types::Stream;
        let mut manager = empty_manager();
        let station = Station::new("Jazz FM", "http://a.test").with_streams(vec![
            Stream::new("http://a.test").with_audio_info(Some("AAC".into()), Some(128)),
            Stream::new("http://b.test").with_audio_info(Some("MP3".into()), Some(64)),
            Stream::new("http://c.test"),
        ]);
        let fav = Favorite::from_station(station);
        let id = fav.id();
        manager.add(fav).unwrap();
        (manager, id)
    }

    #[test]
    fn picking_another_default_moves_the_favorite_and_its_stats_to_the_new_id() {
        let (mut manager, id) = manager_with_three_streams();
        manager.record_play(&id, 60).unwrap();
        let streams = manager.get(&id).unwrap().station.streams.clone();

        manager
            .update(&id, FavoriteUpdate::new().streams(streams, "http://b.test"))
            .unwrap();
        assert!(manager.get(&id).is_none());
        let new_id = url_to_id("http://b.test");
        let fav = manager.get(&new_id).unwrap();
        assert_eq!(fav.url(), "http://b.test");
        assert_eq!(
            stream_urls(fav),
            ["http://a.test", "http://b.test", "http://c.test"]
        );
        assert_eq!(manager.stats(&new_id).play_count, 1);
        assert!(manager.stats(&id).is_empty());
        assert_eq!(manager.count(), 1);
    }

    #[test]
    fn an_update_that_leaves_no_stream_or_takes_another_favorites_is_refused() {
        let (mut manager, id) = manager_with_three_streams();
        manager
            .add(Favorite::new("Other", "http://other.test"))
            .unwrap();
        let before = manager.get(&id).cloned();

        assert!(manager
            .update(&id, FavoriteUpdate::new().streams(Vec::new(), ""))
            .is_err());
        // Its default would be another favorite's
        let taken = vec![crate::data::types::Stream::new("http://other.test")];
        assert!(manager
            .update(
                &id,
                FavoriteUpdate::new().streams(taken, "http://other.test")
            )
            .is_err());
        assert_eq!(manager.get(&id).cloned(), before);
        assert_eq!(manager.count(), 2);
    }

    #[test]
    fn a_favorite_plays_its_default_with_the_other_streams_as_backups() {
        let (mut manager, id) = manager_with_three_streams();
        let streams = manager.get(&id).unwrap().station.streams.clone();
        manager
            .update(&id, FavoriteUpdate::new().streams(streams, "http://c.test"))
            .unwrap();
        // Asked for by any of its addresses that is a favorite's default
        let play = manager.resolve_play(PlayMetadata {
            url: "http://c.test".into(),
            ..Default::default()
        });
        assert_eq!(play.url, "http://c.test");
        assert_eq!(play.backups, ["http://a.test", "http://b.test"]);

        // Not a favorite: the request's own backups stay
        let play = manager.resolve_play(PlayMetadata {
            url: "http://elsewhere.test".into(),
            backups: vec!["http://elsewhere2.test".into()],
            ..Default::default()
        });
        assert_eq!(play.backups, ["http://elsewhere2.test"]);
    }

    #[test]
    fn the_streams_survive_a_save_an_export_and_an_import() {
        let (mut manager, id) = manager_with_three_streams();
        let path = temp_path();
        manager.save_to(&path).unwrap();
        let loaded = FavoritesManager::load_from(&path).unwrap();
        assert_eq!(loaded.get(&id), manager.get(&id));

        let export = path.with_extension("export.json");
        manager.export_to(&export).unwrap();
        let list = read_list(&export).unwrap();
        assert_eq!(
            stream_urls(&list[0]),
            ["http://a.test", "http://b.test", "http://c.test"]
        );
        let mut other = empty_manager();
        other
            .import_list(ImportMode::Add, &list, 100, false)
            .unwrap();
        assert_eq!(
            other.get(&id).unwrap().station,
            manager.get(&id).unwrap().station
        );

        let _ = fs::remove_file(&export);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(storage::backup_path(&path));
    }

    #[test]
    fn directory_play_repairs_only_an_exact_single_stream_save_offline() {
        use crate::data::types::Stream;
        let a = "http://a.test";
        let b = "http://b.test";
        let fresh = Station::new("Directory", a)
            .with_provider("radiotrope", Some("id".into()))
            .with_streams(vec![Stream::new(a), Stream::new(b)]);
        let mut manager = empty_manager();
        let old = Favorite::new("My name", a).with_logo("http://my.test/logo");
        let key = old.id();
        manager.add(old.clone()).unwrap();
        manager.record_play(&key, 120).unwrap();
        let stats = manager.stats(&key);
        let path = temp_path();
        manager.save_to(&path).unwrap();
        assert!(manager.adopt_directory(&fresh, 12));
        manager.save_to(&path).unwrap();
        let manager = FavoritesManager::load_from(&path).unwrap();
        let saved = manager.get(&key).unwrap();
        assert_eq!(saved.station.name, old.station.name);
        assert_eq!(saved.station.logo_url, old.station.logo_url);
        assert_eq!(saved.station.provider_id, fresh.provider_id);
        assert_eq!(saved.station.backups(), [b]);
        assert_eq!(saved.url(), a);
        assert_eq!(manager.stats(&key), stats);
        let _ = fs::remove_dir_all(path.parent().unwrap());

        let mut manager = empty_manager();
        let custom = Station::new("Custom", a)
            .with_streams(vec![Stream::new(a), Stream::new("http://custom.test")]);
        manager.add(Favorite::from_station(custom.clone())).unwrap();
        assert!(!manager.adopt_directory(&fresh, 12));
        assert_eq!(manager.get(&key).unwrap().station, custom);

        let mut manager = empty_manager();
        manager.add(old.clone()).unwrap();
        // The station is a favorite already, under another default
        let mut other = fresh.clone();
        other.set_default(b);
        manager.add(Favorite::from_station(other)).unwrap();
        assert!(!manager.adopt_directory(&fresh, 12));
        assert_eq!(manager.get(&key).unwrap().station, old.station);

        // Saved while another of its streams was the one picked: it keeps
        // that one as its default
        let mut manager = empty_manager();
        manager.add(Favorite::new("Mine", b)).unwrap();
        assert!(manager.adopt_directory(&fresh, 12));
        let saved = &manager.get_by_url(b).unwrap().station;
        assert_eq!((saved.name.as_str(), saved.url.as_str()), ("Mine", b));
        assert_eq!(saved.backups(), [a]);
        assert_eq!(saved.provider_id, fresh.provider_id);
        assert_eq!(manager.count(), 1);

        // Audio details the user gave, or an address the directory doesn't
        // list, make it the user's own
        for own in [
            Favorite::new("Mine", a).with_audio_info(Some("MP3".into()), Some(128)),
            Favorite::new("Mine", "http://a.test/"),
        ] {
            let mut manager = empty_manager();
            manager.add(own.clone()).unwrap();
            assert!(!manager.adopt_directory(&fresh, 12));
            assert_eq!(manager.get(&own.id()).unwrap().station, own.station);
        }
    }

    #[test]
    fn test_resolve_play_favorite_wins() {
        let manager = manager_with_favorite();
        let resolved = manager.resolve_play(PlayMetadata {
            station: None,
            backups: Vec::new(),
            url: "http://resolved.example/other".to_string(),
            name: Some("Search Name".to_string()),
            logo_url: Some("http://search.example/favicon.ico".to_string()),
            country: Some("The Hellenic Republic".to_string()),
            provider_id: Some("uuid-1".to_string()),
        });
        assert_eq!(resolved.url, "http://fav.example/stream");
        assert_eq!(resolved.name.as_deref(), Some("My Station"));
        assert_eq!(
            resolved.logo_url.as_deref(),
            Some("http://fav.example/logo.png")
        );
        assert_eq!(resolved.country.as_deref(), Some("Greece"));
    }

    #[test]
    fn test_resolve_play_fills_gaps_from_request() {
        let mut manager = empty_manager();
        manager
            .add(Favorite::new("Bare", "http://bare.example/stream"))
            .unwrap();
        let resolved = manager.resolve_play(PlayMetadata {
            url: "http://bare.example/stream".to_string(),
            logo_url: Some("http://search.example/logo.png".to_string()),
            country: Some("Germany".to_string()),
            ..Default::default()
        });
        assert_eq!(resolved.name.as_deref(), Some("Bare"));
        assert_eq!(
            resolved.logo_url.as_deref(),
            Some("http://search.example/logo.png")
        );
        assert_eq!(resolved.country.as_deref(), Some("Germany"));
    }

    #[test]
    fn test_resolve_play_not_a_favorite() {
        let manager = manager_with_favorite();
        let request = PlayMetadata {
            url: "http://other/stream".to_string(),
            name: Some("Other".to_string()),
            ..Default::default()
        };
        assert_eq!(manager.resolve_play(request.clone()), request);
    }

    // =========================================================================
    // Two players on one file (`--mcp --standalone`)
    // =========================================================================

    /// A file holding `urls`, and two managers that loaded it
    fn two_players(urls: &[&str]) -> (std::path::PathBuf, FavoritesManager, FavoritesManager) {
        let path = temp_path();
        let mut first = FavoritesManager::new();
        for url in urls {
            first.add(Favorite::new(*url, *url)).unwrap();
        }
        first.force_save_to(&path).unwrap();
        let gui = FavoritesManager::load_from(&path).unwrap();
        let agent = FavoritesManager::load_from(&path).unwrap();
        (path, gui, agent)
    }

    fn urls(manager: &FavoritesManager) -> Vec<String> {
        let mut urls: Vec<_> = manager.all().iter().map(|f| f.url().to_string()).collect();
        urls.sort();
        urls
    }

    fn saved_urls(path: &Path) -> Vec<String> {
        urls(&FavoritesManager::load_from(path).unwrap())
    }

    fn remove_files(path: &Path) {
        if let Some(dir) = path.parent() {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_save_keeps_a_favorite_another_player_added_meanwhile() {
        let (path, mut gui, mut agent) = two_players(&["http://a.test"]);
        // Both add one before either saves
        gui.add(Favorite::new("B", "http://b.test")).unwrap();
        agent.add(Favorite::new("C", "http://c.test")).unwrap();
        agent.save_to(&path).unwrap();
        gui.save_to(&path).unwrap();

        assert_eq!(
            saved_urls(&path),
            ["http://a.test", "http://b.test", "http://c.test"]
        );
        // The agent's player sees the GUI's at its next look
        assert!(agent.reload_if_changed());
        assert_eq!(urls(&agent), saved_urls(&path));
        remove_files(&path);
    }

    #[test]
    fn overlapping_saves_preserve_both_favorites_and_stats() {
        use std::sync::{mpsc, Barrier};

        let (path, mut first, mut second) = two_players(&[]);
        for (manager, url, seconds) in [
            (&mut first, "http://a.test", 60),
            (&mut second, "http://b.test", 120),
        ] {
            manager.add(Favorite::new(url, url)).unwrap();
            manager.add_listening(url, seconds, true).unwrap();
        }

        // Queue both saves behind an independent holder of the same lock.
        let lock = lock_for_save(&path)
            .unwrap()
            .expect("the test folder can lock");
        let start = Barrier::new(3);
        let (done, results) = mpsc::channel();
        std::thread::scope(|scope| {
            for mut manager in [first, second] {
                let (path, start, done) = (&path, &start, done.clone());
                scope.spawn(move || {
                    start.wait();
                    done.send(manager.save_to(path)).unwrap();
                });
            }
            start.wait();
            let while_locked = results.recv_timeout(Duration::from_millis(100));
            drop(lock);
            assert!(matches!(while_locked, Err(mpsc::RecvTimeoutError::Timeout)));
            for _ in 0..2 {
                results.recv().unwrap().unwrap();
            }
        });

        let saved = FavoritesManager::load_from(&path).unwrap();
        assert_eq!(urls(&saved), ["http://a.test", "http://b.test"]);
        assert_eq!(
            saved
                .stats(&url_to_id("http://a.test"))
                .total_listen_time_secs,
            60
        );
        assert_eq!(
            saved
                .stats(&url_to_id("http://b.test"))
                .total_listen_time_secs,
            120
        );
        remove_files(&path);
    }

    #[test]
    fn lock_contention_times_out_and_leaves_the_changes_pending() {
        let (path, mut writer, _) = two_players(&["http://a.test"]);
        writer.add_listening("http://a.test", 60, true).unwrap();
        let lock = lock_for_save(&path)
            .unwrap()
            .expect("the test folder can lock");

        let error = writer.save_to(&path).unwrap_err().to_string();
        assert!(
            error.contains("Timed out waiting for favorites lock"),
            "{error}"
        );
        assert!(writer.is_dirty());
        drop(lock);

        writer.save_to(&path).unwrap();
        let saved = FavoritesManager::load_from(&path).unwrap();
        assert_eq!(
            saved
                .stats(&url_to_id("http://a.test"))
                .total_listen_time_secs,
            60
        );
        remove_files(&path);
    }

    #[test]
    fn a_save_in_two_halves_writes_what_was_held_and_leaves_the_manager_free() {
        let (path, mut gui, _) = two_players(&["http://a.test"]);
        assert!(gui.begin_save_to(&path).is_none(), "nothing to save yet");
        gui.add(Favorite::new("B", "http://b.test")).unwrap();
        let job = gui.begin_save_to(&path).unwrap();

        // Changed while the disk is written: not in this save
        gui.add(Favorite::new("C", "http://c.test")).unwrap();
        gui.add_listening("http://a.test", 60, true).unwrap();
        let done = job.write();
        assert_eq!(saved_urls(&path), ["http://a.test", "http://b.test"]);

        gui.finish_save(done).unwrap();
        assert_eq!(
            urls(&gui),
            ["http://a.test", "http://b.test", "http://c.test"]
        );
        assert!(gui.is_dirty(), "the later changes are still to be saved");

        let done = gui.begin_save_to(&path).unwrap().write();
        gui.finish_save(done).unwrap();
        assert!(!gui.is_dirty());
        assert!(gui.begin_save_to(&path).is_none());
        let saved = FavoritesManager::load_from(&path).unwrap();
        assert_eq!(urls(&saved), urls(&gui));
        assert_eq!(
            saved
                .stats(&url_to_id("http://a.test"))
                .total_listen_time_secs,
            60
        );
        remove_files(&path);
    }

    #[test]
    fn a_save_in_two_halves_takes_in_what_another_player_saved() {
        let (path, mut gui, mut agent) = two_players(&["http://a.test", "http://gone.test"]);
        gui.add(Favorite::new("B", "http://b.test")).unwrap();
        let shown = gui.generation();
        let job = gui.begin_save_to(&path).unwrap();

        // Saved by the other player before this save reaches the disk
        agent.add(Favorite::new("C", "http://c.test")).unwrap();
        agent.remove(&url_to_id("http://gone.test")).unwrap();
        agent.save_to(&path).unwrap();
        gui.finish_save(job.write()).unwrap();

        let all = ["http://a.test", "http://b.test", "http://c.test"];
        assert_eq!(urls(&gui), all);
        assert!(gui.generation() > shown, "the list is drawn again");
        assert!(!gui.is_dirty());
        assert_eq!(saved_urls(&path), all);
        // Nothing new in the file for this manager
        assert!(!gui.reload_if_changed());
        remove_files(&path);
    }

    #[test]
    fn a_save_in_two_halves_that_fails_leaves_the_changes_pending() {
        let (path, mut gui, _) = two_players(&["http://a.test"]);
        gui.add(Favorite::new("B", "http://b.test")).unwrap();
        gui.add_listening("http://a.test", 60, true).unwrap();
        let shown = gui.generation();
        let lock = lock_for_save(&path)
            .unwrap()
            .expect("the test folder can lock");
        let done = gui.begin_save_to(&path).unwrap().write();
        assert!(gui.finish_save(done).is_err());
        assert!(gui.is_dirty());
        assert_eq!(gui.generation(), shown);
        assert_eq!(saved_urls(&path), ["http://a.test"]);
        drop(lock);

        let done = gui.begin_save_to(&path).unwrap().write();
        gui.finish_save(done).unwrap();
        assert!(!gui.is_dirty());
        assert_eq!(saved_urls(&path), ["http://a.test", "http://b.test"]);
        remove_files(&path);
    }

    #[test]
    fn a_save_in_two_halves_overtaken_by_a_whole_save_changes_nothing_here() {
        let (path, mut gui, _) = two_players(&["http://a.test"]);
        gui.add(Favorite::new("B", "http://b.test")).unwrap();
        let job = gui.begin_save_to(&path).unwrap();
        gui.add(Favorite::new("C", "http://c.test")).unwrap();
        gui.save_to(&path).unwrap();
        gui.finish_save(job.write()).unwrap();

        assert!(!gui.is_dirty());
        let all = ["http://a.test", "http://b.test", "http://c.test"];
        assert_eq!(urls(&gui), all);
        assert_eq!(saved_urls(&path), all);
        remove_files(&path);
    }

    #[test]
    fn a_removal_by_another_player_is_not_undone() {
        let (path, mut gui, mut agent) = two_players(&["http://a.test", "http://b.test"]);
        // Unsaved listening time here while the agent removes the other one
        gui.add_listening("http://a.test", 60, true).unwrap();
        agent.remove_by_url("http://b.test").unwrap();
        agent.save_to(&path).unwrap();
        gui.save_to(&path).unwrap();

        let saved = FavoritesManager::load_from(&path).unwrap();
        assert_eq!(urls(&saved), ["http://a.test"]);
        let a = saved.stats(&url_to_id("http://a.test"));
        assert_eq!(a.total_listen_time_secs, 60);
        remove_files(&path);
    }

    #[test]
    fn listening_time_from_both_players_is_kept() {
        let (path, mut gui, mut agent) = two_players(&["http://a.test", "http://b.test"]);
        gui.add_listening("http://a.test", 60, true).unwrap();
        agent.add_listening("http://b.test", 120, true).unwrap();
        agent.save_to(&path).unwrap();
        gui.save_to(&path).unwrap();

        let saved = FavoritesManager::load_from(&path).unwrap();
        let secs = |url| saved.stats(&url_to_id(url)).total_listen_time_secs;
        assert_eq!((secs("http://a.test"), secs("http://b.test")), (60, 120));
        remove_files(&path);
    }

    #[test]
    fn a_change_made_here_wins_over_the_other_players_change_to_that_favorite() {
        let (path, mut gui, mut agent) = two_players(&["http://a.test"]);
        let id = url_to_id("http://a.test");
        gui.update(&id, FavoriteUpdate::new().name("Renamed here"))
            .unwrap();
        agent
            .update(&id, FavoriteUpdate::new().name("Renamed by the agent"))
            .unwrap();
        agent.save_to(&path).unwrap();
        gui.save_to(&path).unwrap();

        let saved = FavoritesManager::load_from(&path).unwrap();
        assert_eq!(saved.get(&id).unwrap().name(), "Renamed here");
        remove_files(&path);
    }

    #[test]
    fn a_change_starts_from_what_another_player_saved() {
        let (path, mut gui, mut agent) = two_players(&["http://a.test"]);
        agent.add(Favorite::new("B", "http://b.test")).unwrap();
        agent.save_to(&path).unwrap();
        // The GUI's next favorite goes after the agent's, and a star on
        // the agent's favorite removes it rather than adding it twice
        gui.add(Favorite::new("C", "http://c.test")).unwrap();
        let order = |url| gui.get_by_url(url).unwrap().sort_order;
        assert!(order("http://c.test") > order("http://b.test"));
        assert_eq!(gui.toggle("B", "http://b.test", None).unwrap(), None);
        gui.save_to(&path).unwrap();

        assert_eq!(saved_urls(&path), ["http://a.test", "http://c.test"]);
        remove_files(&path);
    }

    #[test]
    fn only_another_players_save_is_news() {
        let (path, mut gui, mut agent) = two_players(&["http://a.test"]);
        let generation = gui.generation();
        assert!(!gui.reload_if_changed());

        agent.add(Favorite::new("B", "http://b.test")).unwrap();
        agent.save_to(&path).unwrap();
        assert!(gui.reload_if_changed());
        assert!(gui.generation() > generation);
        // What it holds now is what is saved
        assert!(!gui.is_dirty());

        // Its own save isn't news to it
        gui.add(Favorite::new("C", "http://c.test")).unwrap();
        gui.save_to(&path).unwrap();
        let generation = gui.generation();
        assert!(!gui.reload_if_changed());
        assert_eq!(gui.generation(), generation);
        remove_files(&path);
    }

    #[test]
    fn a_missing_or_damaged_file_is_no_news() {
        let (path, mut gui, _agent) = two_players(&["http://a.test"]);
        fs::remove_file(&path).unwrap();
        assert!(!gui.reload_if_changed());
        assert_eq!(urls(&gui), ["http://a.test"]);

        fs::write(&path, r#"{"version": 1, "favorites": ["#).unwrap();
        assert!(!gui.reload_if_changed());
        assert_eq!(urls(&gui), ["http://a.test"]);

        // The next save writes the file anew
        gui.add(Favorite::new("B", "http://b.test")).unwrap();
        gui.save_to(&path).unwrap();
        assert_eq!(saved_urls(&path), ["http://a.test", "http://b.test"]);
        remove_files(&path);
    }

    #[test]
    fn a_first_save_to_a_file_keeps_what_is_in_it() {
        let (path, _gui, _agent) = two_players(&["http://a.test"]);
        // A list that started empty (the file couldn't be read at startup)
        let mut fresh = FavoritesManager::new();
        fresh.add(Favorite::new("B", "http://b.test")).unwrap();
        fresh.save_to(&path).unwrap();

        assert_eq!(saved_urls(&path), ["http://a.test", "http://b.test"]);
        remove_files(&path);
    }

    fn stats_file(path: &Path) -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(stats_path_for(path)).unwrap()).unwrap()
    }

    #[test]
    fn listening_saves_the_stats_file_only() {
        let (path, mut gui, _agent) = two_players(&["http://a.test"]);
        let before = fs::read_to_string(&path).unwrap();
        let stamp = storage::stamp(&path);

        gui.add_listening("http://a.test", 60, true).unwrap();
        gui.save_to(&path).unwrap();

        assert_eq!(storage::stamp(&path), stamp);
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        let id = url_to_id("http://a.test");
        assert_eq!(
            stats_file(&path)["stations"][&id]["total_listen_time_secs"],
            60
        );
        remove_files(&path);
    }

    #[test]
    fn stats_follow_a_new_stream_url() {
        let mut manager = empty_manager();
        manager.add(Favorite::new("A", "http://a.test")).unwrap();
        manager.add_listening("http://a.test", 120, true).unwrap();
        let old = url_to_id("http://a.test");

        manager
            .update(&old, FavoriteUpdate::new().url("http://a2.test"))
            .unwrap();

        assert!(manager.stats(&old).is_empty());
        let new = manager.stats(&url_to_id("http://a2.test"));
        assert_eq!(new.total_listen_time_secs, 120);
    }

    #[test]
    fn stats_come_back_when_a_removed_favorite_is_added_again() {
        let path = temp_path();
        let mut manager = FavoritesManager::new();
        manager.add(Favorite::new("A", "http://a.test")).unwrap();
        manager.add(Favorite::new("B", "http://b.test")).unwrap();
        manager.add_listening("http://a.test", 300, true).unwrap();
        // Played long ago, then removed: kept for Undo in this run,
        // forgotten at a save after the next start
        manager.stats.insert(
            url_to_id("http://b.test"),
            StationStats {
                play_count: 1,
                total_listen_time_secs: 60,
                last_played: Some(1),
            },
        );
        manager.remove_by_url("http://a.test").unwrap();
        manager.remove_by_url("http://b.test").unwrap();
        manager.save_to(&path).unwrap();

        let mut manager = FavoritesManager::load_from(&path).unwrap();
        assert!(!manager.stats(&url_to_id("http://b.test")).is_empty());
        manager.add(Favorite::new("A", "http://a.test")).unwrap();
        let a = manager.stats(&url_to_id("http://a.test"));
        assert_eq!(a.total_listen_time_secs, 300);
        manager.add_listening("http://a.test", 60, true).unwrap();
        manager.save_to(&path).unwrap();
        assert!(manager.stats(&url_to_id("http://b.test")).is_empty());
        remove_files(&path);
    }

    #[test]
    fn a_damaged_stats_file_costs_the_stats_only() {
        let (path, mut gui, _agent) = two_players(&["http://a.test"]);
        gui.add_listening("http://a.test", 60, true).unwrap();
        gui.save_to(&path).unwrap();
        fs::write(stats_path_for(&path), "{ not json").unwrap();
        let _ = fs::remove_file(storage::backup_path(&stats_path_for(&path)));

        let manager = FavoritesManager::load_from(&path).unwrap();
        assert!(manager.is_favorite("http://a.test"));
        assert!(manager.stats(&url_to_id("http://a.test")).is_empty());
        remove_files(&path);
    }

    fn manual_urls(manager: &FavoritesManager) -> Vec<String> {
        manager
            .sorted(FavoriteSort::Manual)
            .iter()
            .map(|f| f.url().to_string())
            .collect()
    }

    fn list(urls: &[&str]) -> Vec<Favorite> {
        urls.iter().map(|u| Favorite::new(*u, *u)).collect()
    }

    #[test]
    fn adding_a_list_keeps_what_is_here_and_adds_the_rest_at_the_end() {
        let path = temp_path();
        let mut manager = FavoritesManager::new();
        manager.add(Favorite::new("Mine", "http://b.test")).unwrap();
        manager.add(Favorite::new("A", "http://a.test")).unwrap();
        manager.save_to(&path).unwrap();
        let theirs = list(&[
            "http://c.test",
            "http://b.test",
            "http://d.test",
            "http://c.test",
        ]);

        let preview = manager
            .import_list(ImportMode::Add, &theirs, 1000, true)
            .unwrap();
        assert_eq!(manual_urls(&manager), ["http://b.test", "http://a.test"]);
        assert!(!manager.can_undo_import());

        let done = manager
            .import_list(ImportMode::Add, &theirs, 1000, false)
            .unwrap();
        assert_eq!(done, preview);
        assert_eq!((done.added, done.kept, done.removed), (2, 1, 0));
        assert_eq!(
            manual_urls(&manager),
            [
                "http://b.test",
                "http://a.test",
                "http://c.test",
                "http://d.test"
            ]
        );
        // The one here keeps its own name
        assert_eq!(manager.get_by_url("http://b.test").unwrap().name(), "Mine");
        assert!(manager.can_undo_import());
        remove_files(&path);
    }

    #[test]
    fn adding_stops_at_the_cap() {
        let mut manager = FavoritesManager::new();
        manager.add(Favorite::new("A", "http://a.test")).unwrap();
        let done = manager
            .import_list(
                ImportMode::Add,
                &list(&["http://b.test", "http://c.test"]),
                2,
                false,
            )
            .unwrap();
        assert_eq!((done.added, done.over_cap), (1, 1));
        assert_eq!(manager.count(), 2);
    }

    #[test]
    fn replacing_takes_the_list_its_details_and_order_and_keeps_the_stats() {
        let mut manager = FavoritesManager::new();
        for url in ["http://a.test", "http://b.test", "http://x.test"] {
            manager.add(Favorite::new(url, url)).unwrap();
        }
        manager.add_listening("http://a.test", 600, true).unwrap();
        let added_at = manager.get_by_url("http://a.test").unwrap().added_at;
        let mut theirs = list(&["http://c.test", "http://b.test", "http://a.test"]);
        theirs[2].station.name = "A renamed".into();
        theirs[2].added_at = 1;

        let done = manager
            .import_list(ImportMode::Replace, &theirs, 1000, false)
            .unwrap();
        assert_eq!(
            (
                done.added,
                done.updated,
                done.kept,
                done.removed,
                done.reordered
            ),
            (1, 1, 1, 1, true)
        );
        assert_eq!(
            manual_urls(&manager),
            ["http://c.test", "http://b.test", "http://a.test"]
        );
        let a = manager.get_by_url("http://a.test").unwrap();
        assert_eq!(a.name(), "A renamed");
        assert_eq!(a.added_at, added_at);
        assert_eq!(manager.stats(&a.id()).total_listen_time_secs, 600);
    }

    #[test]
    fn replacing_with_the_same_list_changes_nothing() {
        let mut manager = FavoritesManager::new();
        for url in ["http://a.test", "http://b.test"] {
            manager.add(Favorite::new(url, url)).unwrap();
        }
        let generation = manager.generation();
        let same: Vec<Favorite> = manager
            .sorted(FavoriteSort::Manual)
            .into_iter()
            .cloned()
            .collect();
        let done = manager
            .import_list(ImportMode::Replace, &same, 1000, false)
            .unwrap();
        assert!(!done.changes());
        assert_eq!(done.kept, 2);
        assert_eq!(manager.generation(), generation);
    }

    #[test]
    fn replacing_with_too_many_is_refused() {
        let mut manager = FavoritesManager::new();
        manager.add(Favorite::new("A", "http://a.test")).unwrap();
        assert!(manager
            .import_list(
                ImportMode::Replace,
                &list(&["http://b.test", "http://c.test"]),
                1,
                false
            )
            .is_err());
        assert_eq!(manual_urls(&manager), ["http://a.test"]);
    }

    #[test]
    fn an_import_can_be_undone_once() {
        let path = temp_path();
        let mut manager = FavoritesManager::new();
        for url in ["http://a.test", "http://b.test"] {
            manager.add(Favorite::new(url, url)).unwrap();
        }
        manager.save_to(&path).unwrap();
        assert!(manager.undo_import().is_err());

        manager
            .import_list(ImportMode::Replace, &list(&["http://c.test"]), 1000, false)
            .unwrap();
        manager.save_to(&path).unwrap();
        assert_eq!(saved_urls(&path), ["http://c.test"]);

        assert_eq!(manager.undo_import().unwrap(), 2);
        manager.save_to(&path).unwrap();
        assert_eq!(manual_urls(&manager), ["http://a.test", "http://b.test"]);
        assert_eq!(saved_urls(&path), ["http://a.test", "http://b.test"]);
        assert!(!manager.can_undo_import());
        assert!(manager.undo_import().is_err());
        remove_files(&path);
    }

    #[test]
    fn an_exported_file_reads_back_in_order_without_stats() {
        let path = temp_path();
        let mut manager = FavoritesManager::new();
        for url in ["http://a.test", "http://b.test", "http://c.test"] {
            manager.add(Favorite::new(url, url)).unwrap();
        }
        manager.add_listening("http://a.test", 60, true).unwrap();
        manager
            .move_to_edge(&url_to_id("http://c.test"), true)
            .unwrap();
        let file = path.with_file_name("export.json");
        assert_eq!(manager.export_to(&file).unwrap(), 3);
        assert!(!fs::read_to_string(&file).unwrap().contains("listen"));

        let list = read_list(&file).unwrap();
        let urls: Vec<&str> = list.iter().map(|f| f.url()).collect();
        assert_eq!(urls, ["http://c.test", "http://a.test", "http://b.test"]);

        fs::write(&file, "not json").unwrap();
        assert!(read_list(&file).is_err());
        remove_files(&path);
    }

    #[test]
    fn a_file_system_without_locks_saves_without_the_lock() {
        let (path, _, _) = two_players(&[]);
        let lock_path = path.with_file_name("favorites.json.lock");
        let lock = File::create(&lock_path).unwrap();
        let unsupported = |_: &File| {
            Err(TryLockError::Error(std::io::Error::from(
                std::io::ErrorKind::Unsupported,
            )))
        };
        // No error, so the save goes ahead; no lock to hold
        let held = wait_for_lock(lock, &lock_path, unsupported).unwrap();
        assert!(held.is_none());
        remove_files(&path);
    }

    #[test]
    fn a_held_lock_still_times_out() {
        let (path, _, _) = two_players(&[]);
        let lock_path = path.with_file_name("favorites.json.lock");
        let lock = File::create(&lock_path).unwrap();
        let busy = |_: &File| Err(TryLockError::WouldBlock);
        let error = wait_for_lock(lock, &lock_path, busy).unwrap_err();
        assert!(error.to_string().contains("Timed out"), "{error}");
        remove_files(&path);
    }

    #[test]
    fn tidying_drops_the_list_from_before_an_import_after_30_days() {
        let path = temp_path();
        let dir = path.parent().unwrap();
        let before = dir.join(BEFORE_IMPORT_FILE);
        fs::write(&before, "{}").unwrap();
        fs::write(storage::backup_path(&before), "{}").unwrap();
        fs::write(&path, "{}").unwrap();

        let day = Duration::from_secs(24 * 60 * 60);
        assert_eq!(tidy_folder(dir, SystemTime::now() + 29 * day), 0);
        assert!(before.is_file());

        assert_eq!(tidy_folder(dir, SystemTime::now() + 31 * day), 2);
        assert!(!before.exists());
        assert!(!storage::backup_path(&before).exists());
        assert!(path.is_file(), "the favorites stay");
        let _ = fs::remove_dir_all(dir);
    }
}
