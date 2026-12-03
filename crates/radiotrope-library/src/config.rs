//! Configuration for station directory and favorites services.

/// Application metadata
pub mod app {
    /// Application name (used for config directory, etc.)
    pub const NAME: &str = "radiotrope";
}

/// Provider-related configuration
pub mod providers {
    use std::time::Duration;

    /// The Radiotrope station directory (see `providers::radiotrope`)
    pub const RADIOTROPE_API_URL: &str = "https://api.radiotrope.app/v1";

    /// Default search result limit
    pub const DEFAULT_SEARCH_LIMIT: usize = 100;

    /// How long cached genre, country and language lists stay fresh.
    /// They change only as stations are added or retired.
    pub const CATEGORY_CACHE_TTL: Duration = Duration::from_secs(24 * 3600);

    /// How long cached station lists (top, search, category pages) and
    /// single stations stay fresh. The directory publishes every 15
    /// minutes, but little of it changes in a day. A station that fails to
    /// play is looked up again past this cache (see
    /// `StationProvider::get_station_fresh`), so a stream address that
    /// changed meanwhile is found when it is needed.
    pub const STATION_CACHE_TTL: Duration = Duration::from_secs(24 * 3600);

    /// A favorite from the directory is looked up there again once its
    /// stored data is this old, to learn of new stream addresses. Only
    /// with the directory in reach; what is stored is never taken away.
    pub const FAVORITE_CHECK_AFTER: Duration = Duration::from_secs(30 * 24 * 3600);

    /// The most favorites looked up again in one daily pass: as many as
    /// the directory answers for in one request (see
    /// `RadiotropeProvider::lookup_stations`), so a pass is one request
    /// however long the list
    pub const FAVORITE_CHECKS_PER_PASS: usize = 200;

    /// How long "the directory has no such station" is believed. Much
    /// shorter than a station's own answer: the directory's servers are
    /// not all on the same snapshot, so one may not know yet of a station
    /// another just listed, and a day of "no such station" would follow.
    pub const STATION_GONE_CACHE_TTL: Duration = Duration::from_secs(15 * 60);

    /// The largest directory answer taken, counted after it is unpacked
    /// (gzip): a full page of 200 stations is under 200 KB. More than
    /// this is not the directory's doing, and a few KB of gzip can unpack
    /// to gigabytes.
    pub const API_RESPONSE_MAX_BYTES: usize = 8 * 1024 * 1024;

    /// Cached responses older than this are deleted (at startup and once a
    /// day). Until then they are still used when the directory cannot be
    /// reached.
    pub const API_CACHE_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);
}

pub mod caches {
    use std::time::Duration;

    /// A temp file a write left behind (a crash before its rename) is
    /// deleted once it is this old. A write in progress never takes this
    /// long.
    pub const TEMP_FILE_MAX_AGE: Duration = Duration::from_secs(10 * 60);
}
