//! Radiotrope station directory provider
//!
//! Implementation of `StationProvider` for Radiotrope's own directory at
//! <https://api.radiotrope.app/v1>. Its contract is `docs/api.md` in the
//! radiotrope-api repository.
//!
//! The directory pages with cursors; callers here page with offsets. The
//! provider remembers the cursor that continues each list at each offset it
//! has reached, and walks the list from the start for an offset it has not.

use crate::config::providers::{
    CATEGORY_CACHE_TTL, RADIOTROPE_API_URL, STATION_CACHE_TTL, STATION_GONE_CACHE_TTL,
};
use crate::data::countries::{code_for_country, country_name};
use crate::data::languages::{language_code, language_name};
use crate::data::types::{Station, Stream};
use crate::error::{AppError, Result};
use crate::network::client::{
    body_of, etag_of, fetch_json, fetch_json_if_changed, read_body, Fetched,
};
use crate::network::{ApiCache, HttpClient};

use super::traits::StationProvider;
use super::types::{
    genres_of, Category, CategoryType, DirectoryAnswer, SearchOrder, SearchResults, StationFilter,
};

use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

/// `Station.provider` of the directory's stations
pub const PROVIDER_ID: &str = "radiotrope";

/// Largest page the directory gives
const MAX_PAGE: usize = 200;

/// What is cached for a station the directory doesn't have (a 404)
const GONE: &[u8] = b"null";

/// Remembered cursors kept before the oldest lists are forgotten
const MAX_CURSORS: usize = 2000;

/// The most stations the directory looks up in one request
/// (`POST /stations/lookup`); more is refused
pub const LOOKUP_MAX: usize = 200;

// =============================================================================
// API response types (serde)
// =============================================================================

#[derive(Debug, Deserialize)]
struct ApiStation {
    id: String,
    name: String,
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    region: Option<String>,
    #[serde(default)]
    languages: Vec<String>,
    #[serde(default)]
    homepage: Option<String>,
    #[serde(default)]
    genres: Vec<ApiGenre>,
    #[serde(default)]
    logo: Option<String>,
    #[serde(default)]
    streams: Vec<ApiStream>,
}

#[derive(Debug, Deserialize)]
struct ApiStream {
    url: String,
    #[serde(default)]
    codec: Option<String>,
    #[serde(default)]
    bitrate_kbps: Option<u32>,
    #[serde(default)]
    hls: bool,
    #[serde(default)]
    status: Option<String>,
}

impl ApiStream {
    fn into_stream(self) -> Stream {
        Stream {
            url: self.url,
            codec: self.codec.as_deref().and_then(codec_label),
            bitrate: self.bitrate_kbps.filter(|b| *b > 0),
            hls: self.hls,
            status: self.status.filter(|s| !s.is_empty()),
        }
    }
}

#[derive(Debug, Deserialize)]
struct ApiGenre {
    slug: String,
    name: String,
    #[serde(default)]
    stations: usize,
}

#[derive(Debug, Deserialize)]
struct ApiPage {
    stations: Vec<ApiStation>,
    #[serde(default)]
    total: Option<usize>,
    #[serde(default)]
    next_cursor: Option<String>,
}

/// The answer to a lookup of several stations
#[derive(Debug, Deserialize)]
struct ApiLookup {
    /// The stations found, in the order asked
    stations: Vec<ApiStation>,
    /// The ids asked that the directory has no station for
    #[serde(default)]
    missing: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Facet<T> {
    items: Vec<T>,
}

#[derive(Debug, Deserialize)]
struct CodeCount {
    code: String,
    stations: usize,
}

/// An RDS programme type of `/categories`
#[derive(Debug, Deserialize)]
struct ApiCategory {
    code: u8,
    name: String,
    #[serde(default)]
    stations: usize,
}

// =============================================================================
// ApiStation -> Station conversion
// =============================================================================

/// The codec as the player labels it; none for one the directory couldn't name
fn codec_label(codec: &str) -> Option<String> {
    match codec.to_ascii_lowercase().as_str() {
        "" | "other" => None,
        "vorbis" => Some("OGG".into()),
        other => Some(other.to_ascii_uppercase()),
    }
}

impl ApiStation {
    /// The station as the player keeps it, with the directory's streams
    /// in its order: the first is the default, the rest are backups.
    /// `None` for one without streams.
    fn into_station(self) -> Option<Station> {
        let streams: Vec<Stream> = self
            .streams
            .into_iter()
            .filter(|s| !s.url.trim().is_empty())
            .map(ApiStream::into_stream)
            .collect();
        let default = streams.first()?.url.clone();
        // "Greece, Attica", as the player shows a station's place
        let country = self
            .country
            .as_deref()
            .map(|code| country_name(code).unwrap_or_else(|| code.to_string()));
        let region = self.region.filter(|r| !r.trim().is_empty());
        let country = match (country, region) {
            (Some(c), Some(r)) => Some(format!("{c}, {r}")),
            (c, None) => c,
            (None, r) => r,
        };
        let languages: Vec<&str> = self
            .languages
            .iter()
            .map(|code| language_name(code).unwrap_or(code.as_str()))
            .collect();
        let language = Some(languages.join(", ")).filter(|l| !l.is_empty());
        let genres = self.genres.into_iter().map(|g| g.name).collect();
        Some(
            Station::new(self.name, default)
                .with_streams(streams)
                .with_provider(PROVIDER_ID, Some(self.id))
                .with_logo_opt(self.logo.filter(|l| !l.is_empty()))
                .with_metadata(country, language, genres)
                .with_homepage_opt(self.homepage.filter(|h| !h.is_empty())),
        )
    }
}

fn stations_of(list: Vec<ApiStation>) -> Vec<Station> {
    list.into_iter()
        .filter_map(ApiStation::into_station)
        .collect()
}

// =============================================================================
// RadiotropeProvider
// =============================================================================

/// Query parameters of a station list, without its page size and cursor
type ListParams = Vec<(&'static str, String)>;

/// The Radiotrope station directory
pub struct RadiotropeProvider {
    client: HttpClient,
    base_url: String,
    /// (list, offset) -> the cursor that continues the list there
    cursors: Mutex<HashMap<(String, usize), String>>,
    /// The directory said it is busy (429) since this was last taken, and
    /// for how long, if it said: see [`take_busy`](Self::take_busy)
    busy: Mutex<Option<Option<Duration>>>,
}

thread_local! {
    /// This thread's requests are answered from the response cache only
    /// (see [`RadiotropeProvider::from_cache_only`])
    static CACHE_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Something asked for meanwhile was not in the response cache
    static CACHE_MISSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl RadiotropeProvider {
    /// Create a provider for api.radiotrope.app
    ///
    /// Responses are cached on disk (see [`ApiCache`]) and the HTTP
    /// connections are shared with every other provider instance.
    pub fn new() -> Result<Self> {
        Ok(Self {
            client: HttpClient::shared()?.with_cache(ApiCache::open_default()),
            base_url: RADIOTROPE_API_URL.to_string(),
            cursors: Mutex::new(HashMap::new()),
            busy: Mutex::new(None),
        })
    }

    /// Create a provider for the API at `base_url` (for testing), without a
    /// response cache
    pub fn with_base_url(base_url: impl Into<String>) -> Result<Self> {
        Ok(Self {
            client: HttpClient::new()?,
            base_url: base_url.into(),
            cursors: Mutex::new(HashMap::new()),
            busy: Mutex::new(None),
        })
    }

    /// Full URL of `path` with `params`, encoded
    fn url(&self, path: &str, params: &[(&str, String)]) -> Result<reqwest::Url> {
        let mut url = reqwest::Url::parse(&format!("{}{path}", self.base_url))
            .map_err(|e| AppError::Config(format!("Bad directory URL: {e}")))?;
        // No bare "?" when there are none
        if !params.is_empty() {
            url.query_pairs_mut().extend_pairs(params);
        }
        Ok(url)
    }

    /// GET `url` through the response cache. An answer older than `ttl`
    /// is asked about with its ETag: unchanged, it costs a 304 with no
    /// body and is fresh again. Within [`from_cache_only`](Self::from_cache_only)
    /// only a fresh answer is taken, and nothing is sent.
    fn get_cached<T: DeserializeOwned>(&self, url: reqwest::Url, ttl: Duration) -> Result<T> {
        if CACHE_ONLY.get() {
            let fresh = self.client.get_fresh(&format!("GET {url}"), ttl);
            if fresh.is_none() {
                CACHE_MISSED.set(true);
            }
            return fresh.ok_or_else(|| AppError::NotFound("Not in the response cache".into()));
        }
        self.client
            .get_or_revalidate(&format!("GET {url}"), ttl, |etag| {
                let fetched = fetch_json_if_changed(self.client.inner().get(url.clone()), etag);
                if let Some(retry_after) = fetched.as_ref().err().and_then(AppError::busy_for) {
                    *self.busy.lock().unwrap_or_else(|e| e.into_inner()) = Some(retry_after);
                }
                fetched
            })
    }

    /// What `ask` answers from the response cache alone: every answer it
    /// needs fresh there, and nothing sent. `None` when it would have to
    /// ask the directory (or it failed). A caller that spaces out its
    /// requests serves a cached page this way first, with no wait.
    ///
    /// One miss is enough for `None`, also where `ask` goes on without the
    /// answer (a genre's or a programme type's code looked up by name):
    /// what it then says is not what the directory would.
    pub fn from_cache_only<T>(&self, ask: impl FnOnce(&Self) -> Result<T>) -> Option<T> {
        let was = CACHE_ONLY.replace(true);
        let missed_before = CACHE_MISSED.replace(false);
        let answer = ask(self);
        CACHE_ONLY.set(was);
        let missed = CACHE_MISSED.replace(missed_before);
        // Within another `from_cache_only`, that one missed too
        if missed && was {
            CACHE_MISSED.set(true);
        }
        answer.ok().filter(|_| !missed)
    }

    /// Whether the directory said it is busy (HTTP 429) since this was
    /// last asked, and for how long (its `Retry-After`), if it said.
    ///
    /// A busy answer is an error only when nothing is stored for the
    /// request: an entry past its time is served in its place, as when
    /// the directory can't be reached. A caller that sends many requests
    /// (search as you type) asks here, to leave the directory alone for
    /// that long either way.
    pub fn take_busy(&self) -> Option<Option<Duration>> {
        self.busy.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// One page of a station list, `limit` long, from where `cursor` points
    fn fetch_page(
        &self,
        params: &ListParams,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<ApiPage> {
        let mut all = params.clone();
        all.push(("limit", limit.clamp(1, MAX_PAGE).to_string()));
        if let Some(cursor) = cursor {
            all.push(("cursor", cursor.to_string()));
        }
        self.get_cached(self.url("/stations", &all)?, STATION_CACHE_TTL)
    }

    fn remember(&self, list: &str, offset: usize, cursor: &str) {
        let mut cursors = self.cursors.lock().unwrap_or_else(|e| e.into_inner());
        if cursors.len() >= MAX_CURSORS {
            cursors.clear();
        }
        cursors.insert((list.to_string(), offset), cursor.to_string());
    }

    /// The stations of a list from `offset` on, `limit` of them
    fn list(&self, params: ListParams, limit: usize, offset: usize) -> Result<SearchResults> {
        let list = format!("{params:?}");
        let mut cursor = None;
        if offset > 0 {
            let known = self
                .cursors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&(list.clone(), offset))
                .cloned();
            match known {
                Some(c) => cursor = Some(c),
                None => {
                    // Walk from the start, remembering the way
                    let mut at = 0;
                    while at < offset {
                        let page = self.fetch_page(
                            &params,
                            (offset - at).min(MAX_PAGE),
                            cursor.as_deref(),
                        )?;
                        at += page.stations.len();
                        match page.next_cursor {
                            Some(next) if !page.stations.is_empty() => {
                                self.remember(&list, at, &next);
                                cursor = Some(next);
                            }
                            // The list ends before `offset`
                            _ => return Ok(SearchResults::empty()),
                        }
                    }
                }
            }
        }
        let page = self.fetch_page(&params, limit, cursor.as_deref())?;
        if let Some(next) = &page.next_cursor {
            self.remember(&list, offset + page.stations.len(), next);
        }
        Ok(SearchResults {
            total: page.total,
            has_more: page.next_cursor.is_some() && !page.stations.is_empty(),
            stations: stations_of(page.stations),
        })
    }

    /// The directory's genres, most stations first
    fn genres(&self) -> Result<Vec<ApiGenre>> {
        let facet: Facet<ApiGenre> =
            self.get_cached(self.url("/genres", &[])?, CATEGORY_CACHE_TTL)?;
        Ok(facet.items)
    }

    /// The slug of a genre given by name ("Drum and Bass") or slug
    fn genre_slug(&self, genre: &str) -> String {
        let genre = genre.trim();
        if let Ok(genres) = self.genres() {
            if let Some(g) = genres
                .iter()
                .find(|g| g.slug.eq_ignore_ascii_case(genre) || g.name.eq_ignore_ascii_case(genre))
            {
                return g.slug.clone();
            }
        }
        slug(genre)
    }

    /// The directory's RDS programme types, most stations first
    fn programme_types(&self) -> Result<Vec<ApiCategory>> {
        let facet: Facet<ApiCategory> =
            self.get_cached(self.url("/categories", &[])?, CATEGORY_CACHE_TTL)?;
        Ok(facet.items)
    }

    /// The code (1 to 31) of a programme type given by code ("24") or by
    /// name ("Jazz music"); none for one the directory doesn't have
    fn category_param(&self, category: &str) -> Option<String> {
        let category = category.trim();
        if let Ok(code) = category.parse::<u8>() {
            return (1..=31).contains(&code).then(|| code.to_string());
        }
        self.programme_types()
            .ok()?
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(category))
            .map(|c| c.code.to_string())
    }

    /// One station by its directory ID, or by the Radio Browser UUID it was
    /// built from; `None` if the directory doesn't have it
    ///
    /// A cached answer younger than `ttl` is used without asking. With
    /// `Duration::ZERO` the directory is always asked, its answer replaces
    /// the cached one, and the cached one is still what comes back when
    /// the directory can't be reached.
    ///
    /// "No such station" is cached too, for
    /// [`STATION_GONE_CACHE_TTL`] at most.
    fn station_at(&self, path: &str, ttl: Duration) -> Result<Option<Station>> {
        let url = self.url(path, &[])?;
        let gone = self
            .client
            .cache()
            .and_then(|cache| cache.get_any(&format!("GET {url}")))
            .is_some_and(|body| body == GONE);
        let ttl = if gone {
            ttl.min(STATION_GONE_CACHE_TTL)
        } else {
            ttl
        };
        let found: Option<ApiStation> =
            self.client
                .get_or_revalidate(&format!("GET {url}"), ttl, |etag| {
                    let mut request = self.client.inner().get(url.clone());
                    if let Some(tag) = etag {
                        request = request.header(reqwest::header::IF_NONE_MATCH, tag);
                    }
                    let response = request.send()?;
                    match response.status() {
                        reqwest::StatusCode::NOT_MODIFIED => return Ok(Fetched::Unchanged),
                        // Stored as "no such station", which has no tag
                        reqwest::StatusCode::NOT_FOUND => {
                            return Ok(Fetched::New {
                                data: None,
                                body: GONE.to_vec(),
                                etag: None,
                            })
                        }
                        _ => {}
                    }
                    let response = response.error_for_status()?;
                    let etag = etag_of(&response);
                    let body = read_body(response)?;
                    let station = serde_json::from_slice(&body)
                        .map_err(|e| AppError::InvalidResponse(e.to_string()))?;
                    Ok(Fetched::New {
                        data: Some(station),
                        body,
                        etag,
                    })
                })?;
        Ok(found.and_then(ApiStation::into_station))
    }
}

impl RadiotropeProvider {
    /// One station by `id`, from a cached answer younger than `ttl` or
    /// from the directory
    fn station(&self, id: &str, ttl: Duration) -> Result<Option<Station>> {
        // The id goes into the URL path: only an ID's shape is sent
        if is_station_id(id) {
            self.station_at(&format!("/stations/{id}"), ttl)
        } else if is_uuid(id) {
            self.station_at(
                &format!(
                    "/stations/by-source/radio-browser/{}",
                    id.to_ascii_lowercase()
                ),
                ttl,
            )
        } else {
            Ok(None)
        }
    }

    /// What the directory says now of each station in `ids`, in one
    /// request for every [`LOOKUP_MAX`] of them: one answer per id, in
    /// the order asked. For the favorites' monthly check.
    ///
    /// Never from the cache, and not stored in it: the directory doesn't
    /// let this answer be kept. An id that isn't a directory station's
    /// (a Radio Browser UUID, say) is not sent, and is
    /// [`Missing`](DirectoryAnswer::Missing).
    ///
    /// An error means the directory gave no answer (it can't be reached,
    /// or what it sent can't be read), for any of the ids.
    pub fn lookup_stations(&self, ids: &[String]) -> Result<Vec<DirectoryAnswer>> {
        let mut answers: Vec<DirectoryAnswer> = vec![DirectoryAnswer::Missing; ids.len()];
        // Where in `ids` each id that is sent stands
        let asked: Vec<usize> = (0..ids.len()).filter(|&i| is_station_id(&ids[i])).collect();
        let url = self.url("/stations/lookup", &[])?;
        for chunk in asked.chunks(LOOKUP_MAX) {
            let sent: Vec<&str> = chunk.iter().map(|&i| ids[i].as_str()).collect();
            let request = self
                .client
                .inner()
                .post(url.clone())
                .json(&serde_json::json!({ "ids": sent }));
            let (found, _) = fetch_json::<ApiLookup>(request)?;
            for (at, answer) in chunk.iter().zip(answers_of(&sent, found)) {
                answers[*at] = answer;
            }
        }
        Ok(answers)
    }

    /// A provider for the API at `base_url` that caches in `cache` (for
    /// testing and measuring what the cache does)
    pub fn with_base_url_and_cache(base_url: impl Into<String>, cache: ApiCache) -> Result<Self> {
        Ok(Self {
            client: HttpClient::new()?.with_cache(Some(cache)),
            base_url: base_url.into(),
            cursors: Mutex::new(HashMap::new()),
            busy: Mutex::new(None),
        })
    }
}

/// "Drum and Bass" -> "drum-and-bass", the shape of the directory's slugs
/// One answer for each id in `sent`, from what the directory `found`.
///
/// The directory lists the stations in the order asked, leaving out the
/// ids it calls missing. A station there under another id than the one
/// asked in its place is the one that id's station was merged into.
///
/// That reading by place is only trusted when the count fits and the
/// order is the one asked. When not, a station answers the id it carries,
/// and an id with no such station counts as missing: better no news than
/// another station's.
fn answers_of(sent: &[&str], found: ApiLookup) -> Vec<DirectoryAnswer> {
    let ApiLookup { stations, missing } = found;
    let present: Vec<usize> = (0..sent.len())
        .filter(|&i| !missing.iter().any(|m| m == sent[i]))
        .collect();
    let mut answers = vec![DirectoryAnswer::Missing; sent.len()];
    // By place: the count fits, and no station stands in the place of an
    // id whose own station is in the answer too (that id wasn't merged:
    // the order is not the one asked)
    let by_place = stations.len() == present.len()
        && present.iter().zip(&stations).all(|(&at, station)| {
            station.id == sent[at] || !stations.iter().any(|s| s.id == sent[at])
        });
    if by_place {
        for (at, station) in present.into_iter().zip(stations) {
            let same_id = station.id == sent[at];
            // One without streams has nothing to give
            if let Some(station) = station.into_station() {
                answers[at] = if same_id {
                    DirectoryAnswer::Found(station)
                } else {
                    DirectoryAnswer::Merged(station)
                };
            }
        }
    } else {
        for station in stations {
            let ats: Vec<usize> = present
                .iter()
                .copied()
                .filter(|&i| sent[i] == station.id)
                .collect();
            if let (false, Some(station)) = (ats.is_empty(), station.into_station()) {
                for at in ats {
                    answers[at] = DirectoryAnswer::Found(station.clone());
                }
            }
        }
    }
    answers
}

fn slug(text: &str) -> String {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// The ISO 639-3 code of a language given by name or code
fn language_param(language: &str) -> Option<String> {
    let language = language.trim();
    language_code(language).map(str::to_string).or_else(|| {
        (language.len() == 3 && language.chars().all(|c| c.is_ascii_alphabetic()))
            .then(|| language.to_ascii_lowercase())
    })
}

/// The ISO 3166-1 code of a country given by name or code
fn country_param(country: &str) -> Option<String> {
    let country = country.trim();
    if country.len() == 2 && country.chars().all(|c| c.is_ascii_alphabetic()) {
        return Some(country.to_ascii_uppercase());
    }
    code_for_country(country).map(str::to_ascii_uppercase)
}

/// Search text the directory can match: it refuses text with no letters
/// or digits ("!!!")
fn search_text(query: &str) -> Option<String> {
    let query = query.trim();
    query
        .chars()
        .any(char::is_alphanumeric)
        .then(|| query.to_string())
}

/// Whether `id` has the shape of a directory station ID: `st_` and 13
/// characters of its alphabet
fn is_station_id(id: &str) -> bool {
    id.strip_prefix("st_").is_some_and(|rest| {
        rest.len() == 13
            && rest
                .bytes()
                .all(|b| b"0123456789abcdefghjkmnpqrstvwxyz".contains(&b))
    })
}

/// Whether `id` has the shape of a Radio Browser station UUID, such as
/// `9617a958-0601-11e8-ae97-52543be04c81` (favorites saved before the
/// player used this directory carry those)
fn is_uuid(id: &str) -> bool {
    let groups: Vec<&str> = id.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(group, len)| group.len() == len && group.bytes().all(|b| b.is_ascii_hexdigit()))
}

impl StationProvider for RadiotropeProvider {
    fn name(&self) -> &'static str {
        "Radiotrope"
    }

    fn id(&self) -> &'static str {
        PROVIDER_ID
    }

    fn search(&self, query: &str, limit: usize, offset: usize) -> Result<SearchResults> {
        let mut params = ListParams::new();
        if !query.trim().is_empty() {
            match search_text(query) {
                Some(q) => params.push(("q", q)),
                None => return Ok(SearchResults::empty()),
            }
        }
        self.list(params, limit, offset)
    }

    fn browse_categories(&self) -> Result<Vec<Category>> {
        let mut categories = Vec::new();

        for genre in self.genres()? {
            categories.push(
                Category::new(&genre.slug, &genre.name, CategoryType::Genre)
                    .with_station_count(genre.stations),
            );
        }

        let countries: Facet<CodeCount> =
            self.get_cached(self.url("/countries", &[])?, CATEGORY_CACHE_TTL)?;
        for country in countries.items {
            let name = country_name(&country.code).unwrap_or_else(|| country.code.clone());
            categories.push(
                Category::new(&country.code, name, CategoryType::Country)
                    .with_station_count(country.stations)
                    .with_code(Some(country.code)),
            );
        }

        let languages: Facet<CodeCount> =
            self.get_cached(self.url("/languages", &[])?, CATEGORY_CACHE_TTL)?;
        for language in languages.items {
            let name = language_name(&language.code).unwrap_or(&language.code);
            categories.push(
                Category::new(&language.code, name, CategoryType::Language)
                    .with_station_count(language.stations),
            );
        }

        // Nobody's filters wait on the programme types: a directory that
        // can't list them still lists the rest
        for kind in self.programme_types().unwrap_or_default() {
            categories.push(
                Category::new(
                    kind.code.to_string(),
                    &kind.name,
                    CategoryType::ProgrammeType,
                )
                .with_station_count(kind.stations),
            );
        }

        Ok(categories)
    }

    fn browse_category(
        &self,
        category: &Category,
        limit: usize,
        offset: usize,
    ) -> Result<SearchResults> {
        self.search_category(category, "", limit, offset)
    }

    fn search_category(
        &self,
        category: &Category,
        query: &str,
        limit: usize,
        offset: usize,
    ) -> Result<SearchResults> {
        let mut params = ListParams::new();
        let selected = match category.category_type {
            CategoryType::Genre => Some(("genre", category.id.clone())),
            CategoryType::Country => category
                .code
                .as_deref()
                .filter(|c| !c.is_empty())
                .or(Some(category.id.as_str()))
                .and_then(country_param)
                .map(|code| ("country", code)),
            CategoryType::Language => language_param(&category.id).map(|code| ("language", code)),
            CategoryType::ProgrammeType => self
                .category_param(&category.id)
                .map(|code| ("category", code)),
        };
        // A category the directory can't be asked for has no stations
        let Some(selected) = selected else {
            return Ok(SearchResults::empty());
        };
        params.push(selected);
        if !query.trim().is_empty() {
            match search_text(query) {
                Some(q) => params.push(("q", q)),
                None => return Ok(SearchResults::empty()),
            }
        }
        self.list(params, limit, offset)
    }

    fn search_filtered(
        &self,
        filter: &StationFilter,
        limit: usize,
        offset: usize,
    ) -> Result<SearchResults> {
        let text = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        let mut params = ListParams::new();
        if let Some(name) = text(&filter.name) {
            match search_text(&name) {
                Some(q) => params.push(("q", q)),
                None => return Ok(SearchResults::empty()),
            }
        }
        // A country or language the directory can't be asked for matches
        // no station
        if let Some(country) = text(&filter.country) {
            match country_param(&country) {
                Some(code) => params.push(("country", code)),
                None => return Ok(SearchResults::empty()),
            }
        }
        if let Some(language) = text(&filter.language) {
            match language_param(&language) {
                Some(code) => params.push(("language", code)),
                None => return Ok(SearchResults::empty()),
            }
        }
        // Several genres: stations with any of them
        if let Some(genres) = text(&filter.genre) {
            for genre in genres_of(&genres) {
                params.push(("genre", self.genre_slug(genre)));
            }
        }
        if let Some(category) = text(&filter.category) {
            match self.category_param(&category) {
                Some(code) => params.push(("category", code)),
                None => return Ok(SearchResults::empty()),
            }
        }
        match filter.order {
            // The directory's default: most played, or the best match
            // first when a name is given
            SearchOrder::Popular => {}
            SearchOrder::Name => params.push(("sort", "name".to_string())),
            SearchOrder::MostPlayed => params.push(("sort", "popularity".to_string())),
        }
        let mut results = self.list(params, limit, offset)?;
        // Codec and bitrate aren't directory filters: keep this page's
        // stations that pass them
        let audio = StationFilter {
            codec: filter.codec.clone(),
            min_bitrate: filter.min_bitrate,
            ..Default::default()
        };
        results.stations.retain(|s| audio.matches(s));
        Ok(results)
    }

    fn get_popular(&self, limit: usize) -> Result<Vec<Station>> {
        Ok(self.list(ListParams::new(), limit, 0)?.stations)
    }

    fn get_station(&self, id: &str) -> Result<Option<Station>> {
        self.station(id, STATION_CACHE_TTL)
    }

    fn get_station_fresh(&self, id: &str) -> Result<Option<Station>> {
        self.station(id, Duration::ZERO)
    }

    fn report_click(&self, station: &Station) -> Result<()> {
        if station.provider != PROVIDER_ID {
            return Ok(());
        }
        if let Some(id) = station
            .provider_id
            .as_deref()
            .filter(|id| is_station_id(id))
        {
            let url = self.url(&format!("/stations/{id}/play"), &[])?;
            body_of(self.client.inner().post(url))?;
        }
        Ok(())
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    /// A directory on a local port: `answer` gets each request's path and
    /// query and returns (status, body). Returns the base URL and the
    /// requests seen.
    fn serve(
        answer: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                // Skip the headers
                let mut header = String::new();
                while reader.read_line(&mut header).unwrap_or(0) > 2 {
                    header.clear();
                }
                let mut parts = line.split(' ');
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("").to_string();
                log.lock().unwrap().push(format!("{method} {target}"));
                let (status, body) = answer(&target);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (base, seen)
    }

    fn station_json(id: &str, name: &str) -> String {
        format!(
            r#"{{"id":"{id}","name":"{name}","country":"GR","region":"Attica","city":null,
               "languages":["ell","eng"],"homepage":"https://example.gr","geo":null,
               "category":null,"genres":[{{"slug":"pop","name":"Pop"}}],"status":"online",
               "logo":"https://assets.radiotrope.app/stations/{id}.webp?v=1",
               "streams":[{{"url":"https://stream.example.gr/{name}","codec":"aac",
               "bitrate_kbps":128,"hls":false,"status":"online"}},
               {{"url":"https://backup.example.gr/{name}","codec":"mp3",
               "bitrate_kbps":64,"hls":false,"status":"online"}}]}}"#
        )
    }

    /// A list of 5 stations, paged by a cursor that is the next index
    fn five_stations(target: &str) -> (u16, String) {
        let url = reqwest::Url::parse(&format!("http://x{target}")).unwrap();
        let get = |k: &str| {
            url.query_pairs()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.into_owned())
        };
        let limit: usize = get("limit").unwrap().parse().unwrap();
        let start: usize = get("cursor").map_or(0, |c| c.parse().unwrap());
        let end = (start + limit).min(5);
        let stations: Vec<String> = (start..end)
            .map(|i| station_json(&format!("st_000000000000{i}"), &format!("s{i}")))
            .collect();
        let next = if end < 5 {
            format!("\"{end}\"")
        } else {
            "null".into()
        };
        (
            200,
            format!(
                r#"{{"stations":[{}],"total":5,"next_cursor":{next},"snapshot":1}}"#,
                stations.join(",")
            ),
        )
    }

    #[test]
    fn a_station_reads_as_the_player_keeps_it() {
        let api: ApiStation =
            serde_json::from_str(&station_json("st_0000000000001", "Kiss")).unwrap();
        let s = api.into_station().unwrap();
        assert_eq!(s.name, "Kiss");
        assert_eq!(s.url, "https://stream.example.gr/Kiss");
        assert_eq!(s.provider, PROVIDER_ID);
        assert_eq!(s.provider_id.as_deref(), Some("st_0000000000001"));
        assert_eq!(s.country.as_deref(), Some("Greece, Attica"));
        assert_eq!(s.language.as_deref(), Some("Greek, English"));
        assert!(s.genres.contains("Pop"));
        assert_eq!(s.codec.as_deref(), Some("AAC"));
        assert_eq!(s.bitrate, Some(128));
        // Every stream, in the directory's order: the first is the default
        assert_eq!(
            s.streams,
            vec![
                Stream {
                    url: "https://stream.example.gr/Kiss".into(),
                    codec: Some("AAC".into()),
                    bitrate: Some(128),
                    hls: false,
                    status: Some("online".into()),
                },
                Stream {
                    url: "https://backup.example.gr/Kiss".into(),
                    codec: Some("MP3".into()),
                    bitrate: Some(64),
                    hls: false,
                    status: Some("online".into()),
                },
            ]
        );
        assert_eq!(s.backups(), ["https://backup.example.gr/Kiss"]);
        assert_eq!(s.homepage.as_deref(), Some("https://example.gr"));
        assert!(s.logo_url.unwrap().ends_with(".webp?v=1"));

        // Nulls everywhere they may be, and no streams: nothing to play
        let bare: ApiStation = serde_json::from_str(
            r#"{"id":"st_0000000000002","name":"Bare","country":null,"region":null,
                "languages":[],"homepage":null,"genres":[],"logo":null,
                "streams":[{"url":"http://bare.test","codec":"other","bitrate_kbps":null}]}"#,
        )
        .unwrap();
        let s = bare.into_station().unwrap();
        assert_eq!(
            (s.country, s.language, s.codec, s.bitrate),
            (None, None, None, None)
        );
        let silent: ApiStation =
            serde_json::from_str(r#"{"id":"st_0000000000003","name":"Silent","streams":[]}"#)
                .unwrap();
        assert!(silent.into_station().is_none());
    }

    #[test]
    fn offsets_page_through_cursors() {
        let (base, seen) = serve(five_stations);
        let provider = RadiotropeProvider::with_base_url(&base).unwrap();

        let first = provider.search("", 2, 0).unwrap();
        assert_eq!(first.stations.len(), 2);
        assert!(first.has_more);
        assert_eq!(first.total, Some(5));
        // The next page continues from the remembered cursor: one request
        let second = provider.search("", 2, 2).unwrap();
        assert_eq!(second.stations[0].name, "s2");
        let last = provider.search("", 2, 4).unwrap();
        assert_eq!(last.stations.len(), 1);
        assert!(!last.has_more);
        assert_eq!(seen.lock().unwrap().len(), 3);

        // An offset never reached walks there from the start
        let fresh = RadiotropeProvider::with_base_url(&base).unwrap();
        let page = fresh.search("", 1, 3).unwrap();
        assert_eq!(page.stations[0].name, "s3");
        // Past the end
        assert!(fresh.search("", 2, 9).unwrap().stations.is_empty());
    }

    #[test]
    fn filters_become_directory_parameters() {
        let (base, seen) = serve(|target| {
            if target.starts_with("/v1/genres") {
                (
                    200,
                    r#"{"items":[{"slug":"drum-and-bass","name":"Drum and Bass","stations":3}],"snapshot":1}"#
                        .into(),
                )
            } else {
                (
                    200,
                    r#"{"stations":[],"total":0,"next_cursor":null,"snapshot":1}"#.into(),
                )
            }
        });
        let provider = RadiotropeProvider::with_base_url(&base).unwrap();
        let filter = StationFilter {
            name: Some(" kiss ".into()),
            genre: Some("drum and bass".into()),
            country: Some("Greece".into()),
            language: Some("greek".into()),
            codec: Some("AAC".into()),
            min_bitrate: Some(96),
            category: None,
            order: SearchOrder::Name,
        };
        provider.search_filtered(&filter, 20, 0).unwrap();
        let seen = seen.lock().unwrap();
        let list = seen.last().unwrap();
        for part in [
            "q=kiss",
            "country=GR",
            "language=ell",
            "genre=drum-and-bass",
            "sort=name",
            "limit=20",
        ] {
            assert!(list.contains(part), "{part} not in {list}");
        }
        assert!(!list.contains("codec"), "{list}");
    }

    #[test]
    fn several_genres_a_programme_type_and_most_played_become_parameters() {
        let (base, seen) = serve(|target| {
            let body = if target.starts_with("/v1/genres") {
                r#"{"items":[{"slug":"jazz","name":"Jazz","stations":4},
                    {"slug":"blues","name":"Blues","stations":3}],"snapshot":1}"#
            } else if target.starts_with("/v1/categories") {
                r#"{"items":[{"code":24,"name":"Jazz music","stations":18}],"snapshot":1}"#
            } else {
                r#"{"stations":[],"total":0,"next_cursor":null,"snapshot":1}"#
            };
            (200, body.into())
        });
        let provider = RadiotropeProvider::with_base_url(&base).unwrap();
        let filter = StationFilter {
            name: Some("fm".into()),
            genre: Some("Jazz, blues".into()),
            category: Some("jazz music".into()),
            order: SearchOrder::MostPlayed,
            ..Default::default()
        };
        provider.search_filtered(&filter, 20, 0).unwrap();
        let list = seen.lock().unwrap().last().unwrap().clone();
        for part in [
            "q=fm",
            "genre=jazz&genre=blues",
            "category=24",
            "sort=popularity",
        ] {
            assert!(list.contains(part), "{part} not in {list}");
        }

        // By its code, without asking for the list; one out of range or
        // unknown finds nothing and isn't sent
        let by_code = StationFilter {
            category: Some("7".into()),
            ..Default::default()
        };
        provider.search_filtered(&by_code, 20, 0).unwrap();
        assert!(seen.lock().unwrap().last().unwrap().contains("category=7"));
        let before = seen.lock().unwrap().len();
        for unknown in ["32", "0", "Polka music"] {
            let filter = StationFilter {
                category: Some(unknown.into()),
                ..Default::default()
            };
            let found = provider.search_filtered(&filter, 20, 0).unwrap();
            assert!(found.stations.is_empty(), "{unknown}");
        }
        assert!(
            seen.lock().unwrap()[before..]
                .iter()
                .all(|r| !r.contains("/v1/stations")),
            "no station list was asked for"
        );
    }

    #[test]
    fn unknown_filters_and_bare_punctuation_find_nothing_without_asking() {
        let provider = RadiotropeProvider::with_base_url("http://127.0.0.1:9").unwrap();
        assert!(provider.search("!!!", 10, 0).unwrap().stations.is_empty());
        let nowhere = StationFilter {
            country: Some("Atlantis".into()),
            ..Default::default()
        };
        assert!(provider
            .search_filtered(&nowhere, 10, 0)
            .unwrap()
            .stations
            .is_empty());
    }

    #[test]
    fn codec_and_bitrate_are_kept_on_the_page() {
        let (base, _) = serve(|_| {
            (
                200,
                format!(
                    r#"{{"stations":[{}],"total":1,"next_cursor":null,"snapshot":1}}"#,
                    station_json("st_0000000000001", "a")
                ),
            )
        });
        let provider = RadiotropeProvider::with_base_url(&base).unwrap();
        let mp3 = StationFilter {
            codec: Some("mp3".into()),
            ..Default::default()
        };
        assert!(provider
            .search_filtered(&mp3, 5, 0)
            .unwrap()
            .stations
            .is_empty());
        let aac = StationFilter {
            codec: Some("aac".into()),
            min_bitrate: Some(128),
            ..Default::default()
        };
        assert_eq!(
            provider.search_filtered(&aac, 5, 0).unwrap().stations.len(),
            1
        );
    }

    fn temp_cache(name: &str) -> ApiCache {
        let dir = std::env::temp_dir().join(format!(
            "radiotrope-provider-cache-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        ApiCache::with_dir(dir).unwrap()
    }

    /// The station's stream address changes in the directory while its
    /// old answer is still fresh in the cache: the usual lookup and the
    /// lists keep the old one for the day, the lookup after a failed play
    /// gets the new one, and from then on so does everything else.
    #[test]
    fn a_fresh_lookup_goes_past_the_cache_and_renews_it() {
        use std::sync::atomic::{AtomicBool, Ordering};
        const ID: &str = "st_0000000000001";
        let moved = Arc::new(AtomicBool::new(false));
        let down = Arc::new(AtomicBool::new(false));
        let (is_moved, is_down) = (moved.clone(), down.clone());
        let (base, seen) = serve(move |_| {
            if is_down.load(Ordering::SeqCst) {
                return (503, "{}".into());
            }
            let name = if is_moved.load(Ordering::SeqCst) {
                "new"
            } else {
                "old"
            };
            (200, station_json(ID, name))
        });
        let cache = temp_cache("fresh");
        let provider = RadiotropeProvider::with_base_url_and_cache(&base, cache.clone()).unwrap();
        let url_of = |s: Option<Station>| s.unwrap().url;

        assert_eq!(
            url_of(provider.get_station(ID).unwrap()),
            "https://stream.example.gr/old"
        );
        moved.store(true, Ordering::SeqCst);
        // Within the day: the cached answer, and no request
        assert_eq!(
            url_of(provider.get_station(ID).unwrap()),
            "https://stream.example.gr/old"
        );
        assert_eq!(seen.lock().unwrap().len(), 1);

        // After a failed play: the directory itself
        assert_eq!(
            url_of(provider.get_station_fresh(ID).unwrap()),
            "https://stream.example.gr/new"
        );
        assert_eq!(seen.lock().unwrap().len(), 2);
        // Which renewed the cache for the usual lookup
        assert_eq!(
            url_of(provider.get_station(ID).unwrap()),
            "https://stream.example.gr/new"
        );
        assert_eq!(seen.lock().unwrap().len(), 2);

        // The directory is down: a fresh lookup still answers, with what
        // is stored
        down.store(true, Ordering::SeqCst);
        assert_eq!(
            url_of(provider.get_station_fresh(ID).unwrap()),
            "https://stream.example.gr/new"
        );
        assert_eq!(seen.lock().unwrap().len(), 3);
        let _ = std::fs::remove_dir_all(cache.dir());
    }

    /// A directory that sends ETags: a request whose `If-None-Match` is
    /// the tag of what `answer` gives now gets a 304 with no body.
    /// Returns the base URL and the status each request got.
    fn serve_tagged(
        answer: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
    ) -> (String, Arc<Mutex<Vec<u16>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut condition = None;
                let mut header = String::new();
                while reader.read_line(&mut header).unwrap_or(0) > 2 {
                    if let Some((name, value)) = header.split_once(':') {
                        if name.eq_ignore_ascii_case("if-none-match") {
                            condition = Some(value.trim().to_string());
                        }
                    }
                    header.clear();
                }
                let target = line.split(' ').nth(1).unwrap_or("").to_string();
                let (status, body) = answer(&target);
                // A weak tag of the content, as the directory sends
                let tag = format!("W/\"{:032x}\"", crate::data::types::fnv1a(body.as_bytes()));
                let (status, tag_line, body) = match status {
                    200 if condition.as_deref() == Some(&tag) => {
                        (304, format!("ETag: {tag}\r\n"), String::new())
                    }
                    200 => (200, format!("ETag: {tag}\r\n"), body),
                    other => (other, String::new(), body),
                };
                log.lock().unwrap().push(status);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{tag_line}\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (base, seen)
    }

    fn make_old(cache: &ApiCache) {
        for entry in std::fs::read_dir(cache.dir()).unwrap().flatten() {
            std::fs::File::options()
                .write(true)
                .open(entry.path())
                .unwrap()
                .set_modified(
                    std::time::SystemTime::now() - STATION_CACHE_TTL - Duration::from_secs(1),
                )
                .unwrap();
        }
    }

    /// A page the response cache has fresh is answered from it alone, with
    /// no request; one it has past its time, or not at all, is not (and
    /// still nothing is sent)
    #[test]
    fn a_page_from_the_cache_only_sends_nothing() {
        let (base, seen) = serve(five_stations);
        let cache = temp_cache("cache-only");
        let provider = RadiotropeProvider::with_base_url_and_cache(&base, cache.clone()).unwrap();
        let page = |p: &RadiotropeProvider, offset| {
            p.search_filtered(&StationFilter::default(), 2, offset)
        };
        assert!(provider.from_cache_only(|p| page(p, 0)).is_none());
        assert!(seen.lock().unwrap().is_empty(), "nothing sent");

        // Two pages asked for once, then a new session (no cursors kept)
        page(&provider, 0).unwrap();
        page(&provider, 2).unwrap();
        let asked = seen.lock().unwrap().len();
        let again = RadiotropeProvider::with_base_url_and_cache(&base, cache.clone()).unwrap();
        let cached = again
            .from_cache_only(|p| page(p, 2))
            .expect("from the cache");
        assert_eq!(cached.stations.len(), 2);
        assert!(
            again.from_cache_only(|p| page(p, 4)).is_none(),
            "never asked for"
        );
        assert_eq!(seen.lock().unwrap().len(), asked, "nothing sent");
        // The thread asks the directory again as usual afterwards
        assert_eq!(page(&again, 4).unwrap().stations.len(), 1);
        assert_eq!(seen.lock().unwrap().len(), asked + 1);

        // Past its time: not served from the cache alone
        make_old(&cache);
        assert!(again.from_cache_only(|p| page(p, 2)).is_none());
        assert_eq!(seen.lock().unwrap().len(), asked + 1);

        // A programme type given by name is looked up in a list the cache
        // doesn't have: no answer, not "no such type, so no stations"
        let jazz = StationFilter {
            category: Some("Jazz music".into()),
            ..Default::default()
        };
        assert!(again
            .from_cache_only(|p| p.search_filtered(&jazz, 2, 0))
            .is_none());
        assert_eq!(seen.lock().unwrap().len(), asked + 1);
        let _ = std::fs::remove_dir_all(cache.dir());
    }

    /// How long a list takes from the disk cache (what Search Stations
    /// waits for when its field is emptied and the filters' list comes
    /// back). `SAYT_BODY` is a file with an answer of `/v1/stations`:
    ///
    /// ```sh
    /// SAYT_BODY=<file> cargo test --release -p radiotrope-library \
    ///     measure_a_list_from_the_disk_cache -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "a measurement"]
    fn measure_a_list_from_the_disk_cache() {
        let Ok(file) = std::env::var("SAYT_BODY") else {
            return;
        };
        let body = std::fs::read_to_string(file).expect("the answer");
        let (base, seen) = serve_tagged(move |_| (200, body.clone()));
        let cache = temp_cache("measure");
        let provider = RadiotropeProvider::with_base_url_and_cache(&base, cache.clone()).unwrap();
        let list = || {
            let start = std::time::Instant::now();
            let found = provider
                .search_filtered(&StationFilter::default(), 100, 0)
                .unwrap();
            (start.elapsed(), found.stations.len())
        };
        let (asked, stations) = list();
        let mut times: Vec<Duration> = (0..500).map(|_| list().0).collect();
        times.sort();
        assert_eq!(seen.lock().unwrap().len(), 1, "one request, then the cache");
        println!(
            "{stations} stations: asked for in {asked:?}; from the disk cache in {:?} \
             (middle), {:?} (95th), {:?} (longest)",
            times[times.len() / 2],
            times[times.len() * 95 / 100],
            times[times.len() - 1]
        );
        let _ = std::fs::remove_dir_all(cache.dir());
    }

    /// A busy directory (429): a list stored before is served, old as it
    /// is, and the provider still says the directory asked to be left
    /// alone. With nothing stored, it is the error.
    #[test]
    fn a_busy_directory_is_told_also_when_an_old_list_is_served() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let busy = Arc::new(AtomicBool::new(false));
        let now = busy.clone();
        let (base, seen) = serve_tagged(move |target| {
            if now.load(Ordering::SeqCst) {
                (429, "{}".into())
            } else {
                five_stations(target)
            }
        });
        let cache = temp_cache("busy");
        let provider = RadiotropeProvider::with_base_url_and_cache(&base, cache.clone()).unwrap();
        let first = provider.search("s", 5, 0).unwrap();
        assert_eq!(provider.take_busy(), None);
        make_old(&cache);
        busy.store(true, Ordering::SeqCst);
        // The old list, and the word that the directory is busy, once
        let old = provider.search("s", 5, 0).unwrap();
        assert_eq!(old.stations.len(), first.stations.len());
        assert_eq!(provider.take_busy(), Some(None));
        assert_eq!(provider.take_busy(), None);
        // Nothing stored for this one: the error, and the word too
        let e = provider.search("other", 5, 0).expect_err("an error");
        assert_eq!(e.busy_for(), Some(None));
        assert_eq!(provider.take_busy(), Some(None));
        assert_eq!(*seen.lock().unwrap(), vec![200, 429, 429]);
        let _ = std::fs::remove_dir_all(cache.dir());
    }

    /// A day-old list is asked about, not downloaded again: unchanged, it
    /// costs a 304 and is good for another day. The same for the lookup
    /// past the cache after a failed play, and for a station since
    /// retired (a 404, which has no tag).
    #[test]
    fn day_old_answers_are_revalidated_with_their_etag() {
        use std::sync::atomic::{AtomicU8, Ordering};
        const ID: &str = "st_0000000000001";
        // 0: as first seen; 1: the station moved; 2: it was retired
        let state = Arc::new(AtomicU8::new(0));
        let now = state.clone();
        let (base, seen) = serve_tagged(move |target| {
            if target.contains("/stations/st_") {
                match now.load(Ordering::SeqCst) {
                    0 => (200, station_json(ID, "old")),
                    1 => (200, station_json(ID, "new")),
                    _ => (404, "{}".into()),
                }
            } else {
                five_stations(target)
            }
        });
        let cache = temp_cache("etag");
        let provider = RadiotropeProvider::with_base_url_and_cache(&base, cache.clone()).unwrap();
        let statuses = || -> Vec<u16> { seen.lock().unwrap().clone() };
        let names = |provider: &RadiotropeProvider| -> Vec<String> {
            let found = provider.search("s", 5, 0).unwrap();
            found.stations.into_iter().map(|s| s.name).collect()
        };

        // A list: 200, then nothing within the day, then a 304 a day later
        let first = names(&provider);
        assert_eq!(names(&provider), first);
        make_old(&cache);
        assert_eq!(names(&provider), first);
        assert_eq!(statuses(), vec![200, 304]);
        // The 304 made it fresh: no third request
        assert_eq!(names(&provider), first);
        assert_eq!(statuses().len(), 2);

        // A station: the lookup past the cache is a 304 while it is the
        // same, the new answer once it moved, and "gone" once retired
        let url_of = |s: Option<Station>| s.map(|s| s.url);
        let old = Some("https://stream.example.gr/old".to_string());
        let new = Some("https://stream.example.gr/new".to_string());
        assert_eq!(url_of(provider.get_station(ID).unwrap()), old);
        assert_eq!(url_of(provider.get_station_fresh(ID).unwrap()), old);
        state.store(1, Ordering::SeqCst);
        assert_eq!(url_of(provider.get_station_fresh(ID).unwrap()), new);
        assert_eq!(url_of(provider.get_station_fresh(ID).unwrap()), new);
        state.store(2, Ordering::SeqCst);
        assert_eq!(url_of(provider.get_station_fresh(ID).unwrap()), None);
        // Back again: the stored "gone" has no tag, so the whole answer
        state.store(1, Ordering::SeqCst);
        assert_eq!(url_of(provider.get_station_fresh(ID).unwrap()), new);
        assert_eq!(statuses()[2..], [200, 304, 200, 304, 404, 200]);
        let _ = std::fs::remove_dir_all(cache.dir());
    }

    /// One of the directory's servers doesn't know yet of a station
    /// another listed: its "no such station" is believed for a quarter of
    /// an hour, not for the day a station's answer is
    #[test]
    fn no_such_station_is_believed_for_minutes_not_for_the_day() {
        use std::sync::atomic::{AtomicBool, Ordering};
        const ID: &str = "st_0000000000001";
        let known = Arc::new(AtomicBool::new(false));
        let is_known = known.clone();
        let (base, seen) = serve(move |_| {
            if is_known.load(Ordering::SeqCst) {
                (200, station_json(ID, "new"))
            } else {
                (404, "{}".into())
            }
        });
        let cache = temp_cache("gone");
        let provider = RadiotropeProvider::with_base_url_and_cache(&base, cache.clone()).unwrap();
        let make_old = |age: Duration| {
            for entry in std::fs::read_dir(cache.dir()).unwrap().flatten() {
                std::fs::File::options()
                    .write(true)
                    .open(entry.path())
                    .unwrap()
                    .set_modified(std::time::SystemTime::now() - age)
                    .unwrap();
            }
        };
        assert!(provider.get_station(ID).unwrap().is_none());
        known.store(true, Ordering::SeqCst);
        // Moments later: not asked again
        assert!(provider.get_station(ID).unwrap().is_none());
        assert_eq!(seen.lock().unwrap().len(), 1);
        // After the quarter of an hour: asked, and there
        make_old(STATION_GONE_CACHE_TTL + Duration::from_secs(1));
        assert!(provider.get_station(ID).unwrap().is_some());
        assert_eq!(seen.lock().unwrap().len(), 2);
        // A station that is there is good for the day
        make_old(STATION_GONE_CACHE_TTL + Duration::from_secs(1));
        assert!(provider.get_station(ID).unwrap().is_some());
        assert_eq!(seen.lock().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(cache.dir());
    }

    /// Station lists are fresh for a day, and outlive the directory
    #[test]
    fn a_station_list_is_asked_for_once_a_day_and_kept_when_the_directory_is_down() {
        use std::sync::atomic::{AtomicBool, Ordering};
        assert_eq!(STATION_CACHE_TTL, Duration::from_secs(24 * 3600));
        let down = Arc::new(AtomicBool::new(false));
        let is_down = down.clone();
        let (base, seen) = serve(move |target| {
            if is_down.load(Ordering::SeqCst) {
                (503, "{}".into())
            } else {
                five_stations(target)
            }
        });
        let cache = temp_cache("list");
        let provider = RadiotropeProvider::with_base_url_and_cache(&base, cache.clone()).unwrap();
        let names = |provider: &RadiotropeProvider| -> Vec<String> {
            let found = provider.search("s", 5, 0).unwrap();
            found.stations.into_iter().map(|s| s.name).collect()
        };
        let first = names(&provider);
        assert_eq!(first.len(), 5);
        assert_eq!(names(&provider), first);
        assert_eq!(seen.lock().unwrap().len(), 1);

        // A day later (the stored answer made that old) the directory is
        // asked again; it is down, and the old answer is what shows
        down.store(true, Ordering::SeqCst);
        for entry in std::fs::read_dir(cache.dir()).unwrap().flatten() {
            std::fs::File::options()
                .write(true)
                .open(entry.path())
                .unwrap()
                .set_modified(
                    std::time::SystemTime::now() - STATION_CACHE_TTL - Duration::from_secs(1),
                )
                .unwrap();
        }
        assert_eq!(names(&provider), first);
        assert_eq!(seen.lock().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(cache.dir());
    }

    #[test]
    fn stations_are_looked_up_by_id_or_radio_browser_uuid() {
        let (base, seen) = serve(|target| {
            if target == "/v1/stations/st_0000000000001"
                || target
                    == "/v1/stations/by-source/radio-browser/9617a958-0601-11e8-ae97-52543be04c81"
            {
                (200, station_json("st_0000000000001", "Found"))
            } else {
                (
                    404,
                    r#"{"error":{"code":"not_found","message":"No station"}}"#.into(),
                )
            }
        });
        let provider = RadiotropeProvider::with_base_url(&base).unwrap();
        let found = provider.get_station("st_0000000000001").unwrap().unwrap();
        assert_eq!(found.name, "Found");
        let moved = provider
            .get_station("9617A958-0601-11E8-AE97-52543BE04C81")
            .unwrap()
            .unwrap();
        assert_eq!(moved.provider_id.as_deref(), Some("st_0000000000001"));
        assert!(provider.get_station("st_000000000000z").unwrap().is_none());
        // Not an ID's shape: never sent
        let before = seen.lock().unwrap().len();
        assert!(provider.get_station("../countries").unwrap().is_none());
        assert!(provider
            .get_station("st_0000000000001/x")
            .unwrap()
            .is_none());
        assert_eq!(seen.lock().unwrap().len(), before);
    }

    /// A directory that answers `POST /v1/stations/lookup`: `answer` gets
    /// the ids asked and returns (status, body). Returns the base URL and
    /// the ids of each request.
    #[allow(clippy::type_complexity)]
    fn serve_lookup(
        answer: impl Fn(&[String]) -> (u16, String) + Send + Sync + 'static,
    ) -> (String, Arc<Mutex<Vec<Vec<String>>>>) {
        use std::io::Read;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with("POST /v1/stations/lookup "), "{line}");
                let (mut length, mut json) = (0, false);
                let mut header = String::new();
                while reader.read_line(&mut header).unwrap_or(0) > 2 {
                    if let Some((name, value)) = header.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                        if name.eq_ignore_ascii_case("content-type") {
                            json = value.trim() == "application/json";
                        }
                    }
                    header.clear();
                }
                assert!(json, "the ids are sent as JSON");
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let ids: Vec<String> = serde_json::from_value(body["ids"].clone()).unwrap();
                let (status, body) = answer(&ids);
                log.lock().unwrap().push(ids);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                     Cache-Control: no-store\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (base, seen)
    }

    fn station_id(i: usize) -> String {
        format!("st_{i:013}")
    }

    /// The lookup's answer for `stations` (id, name) and `missing`
    fn lookup_json(stations: &[(String, &str)], missing: &[String]) -> String {
        let stations: Vec<String> = stations
            .iter()
            .map(|(id, name)| station_json(id, name))
            .collect();
        format!(
            r#"{{"stations":[{}],"missing":{},"snapshot":1}}"#,
            stations.join(","),
            serde_json::to_string(missing).unwrap()
        )
    }

    #[test]
    fn several_stations_are_looked_up_in_one_request() {
        // The directory: 1 is as asked, 2 was merged into 9, 3 is retired
        let (base, seen) = serve_lookup(|ids| {
            assert_eq!(ids, [station_id(1), station_id(2), station_id(3)]);
            (
                200,
                lookup_json(
                    &[(station_id(1), "one"), (station_id(9), "nine")],
                    &[station_id(3)],
                ),
            )
        });
        let provider = RadiotropeProvider::with_base_url(&base).unwrap();
        // With one id that isn't a directory station's, which isn't sent
        let ids = [
            station_id(1),
            "9617a958-0601-11e8-ae97-52543be04c81".to_string(),
            station_id(2),
            station_id(3),
        ];
        let answers = provider.lookup_stations(&ids).unwrap();
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(answers.len(), 4);
        match &answers[0] {
            DirectoryAnswer::Found(station) => {
                assert_eq!(station.provider_id, Some(station_id(1)));
                assert_eq!(station.url, "https://stream.example.gr/one");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(answers[1], DirectoryAnswer::Missing);
        match &answers[2] {
            DirectoryAnswer::Merged(station) => {
                assert_eq!(station.provider_id, Some(station_id(9)));
                assert_eq!(station.provider, PROVIDER_ID);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(answers[3], DirectoryAnswer::Missing);

        // Nothing to ask: no request
        assert!(provider.lookup_stations(&[]).unwrap().is_empty());
        let none = provider.lookup_stations(&["custom".to_string()]).unwrap();
        assert_eq!(none, [DirectoryAnswer::Missing]);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_long_list_is_looked_up_two_hundred_at_a_time() {
        let (base, seen) = serve_lookup(|ids| {
            let found: Vec<(String, &str)> = ids.iter().map(|id| (id.clone(), "s")).collect();
            (200, lookup_json(&found, &[]))
        });
        let provider = RadiotropeProvider::with_base_url(&base).unwrap();
        let ids: Vec<String> = (0..LOOKUP_MAX + 1).map(station_id).collect();
        let answers = provider.lookup_stations(&ids).unwrap();
        assert_eq!(answers.len(), LOOKUP_MAX + 1);
        for (id, answer) in ids.iter().zip(&answers) {
            match answer {
                DirectoryAnswer::Found(station) => {
                    assert_eq!(station.provider_id.as_ref(), Some(id))
                }
                other => panic!("{other:?}"),
            }
        }
        let sizes: Vec<usize> = seen.lock().unwrap().iter().map(Vec::len).collect();
        assert_eq!(sizes, [LOOKUP_MAX, 1]);
    }

    /// An answer whose stations can't be told apart by their place gives
    /// each station only to the id it carries
    #[test]
    fn a_lookup_answer_that_doesnt_add_up_is_read_by_id_only() {
        // Three asked, none called missing, two stations: 5 could be 2's
        // survivor or 3's
        let (base, _seen) = serve_lookup(|_| {
            (
                200,
                lookup_json(&[(station_id(1), "one"), (station_id(5), "five")], &[]),
            )
        });
        let provider = RadiotropeProvider::with_base_url(&base).unwrap();
        let ids = [station_id(1), station_id(2), station_id(3)];
        let answers = provider.lookup_stations(&ids).unwrap();
        assert!(matches!(answers[0], DirectoryAnswer::Found(_)));
        assert_eq!(
            answers[1..],
            [DirectoryAnswer::Missing, DirectoryAnswer::Missing]
        );
    }

    /// The right stations in another order than asked: no id was merged,
    /// and none takes its neighbour's station
    #[test]
    fn a_lookup_answer_in_another_order_merges_nothing() {
        let (base, _seen) = serve_lookup(|_| {
            (
                200,
                lookup_json(
                    &[
                        (station_id(1), "one"),
                        (station_id(3), "three"),
                        (station_id(2), "two"),
                    ],
                    &[],
                ),
            )
        });
        let provider = RadiotropeProvider::with_base_url(&base).unwrap();
        let ids = [station_id(1), station_id(2), station_id(3)];
        let answers = provider.lookup_stations(&ids).unwrap();
        for (id, answer) in ids.iter().zip(&answers) {
            match answer {
                DirectoryAnswer::Found(station) => {
                    assert_eq!(station.provider_id.as_ref(), Some(id))
                }
                other => panic!("{other:?}"),
            }
        }
    }

    /// Two favorites of one station, and a station merged into one that
    /// was asked about too: the directory repeats the station, in place
    #[test]
    fn a_lookup_answer_may_repeat_a_station() {
        let (base, _seen) = serve_lookup(|_| {
            (
                200,
                lookup_json(
                    &[
                        (station_id(1), "one"),
                        (station_id(1), "one"),
                        (station_id(9), "nine"),
                        (station_id(9), "nine"),
                    ],
                    &[],
                ),
            )
        });
        let provider = RadiotropeProvider::with_base_url(&base).unwrap();
        let ids = [station_id(1), station_id(1), station_id(2), station_id(9)];
        let answers = provider.lookup_stations(&ids).unwrap();
        assert!(matches!(answers[0], DirectoryAnswer::Found(_)));
        assert!(matches!(answers[1], DirectoryAnswer::Found(_)));
        match &answers[2] {
            DirectoryAnswer::Merged(station) => {
                assert_eq!(station.provider_id, Some(station_id(9)))
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(answers[3], DirectoryAnswer::Found(_)));
    }

    #[test]
    fn a_lookup_the_directory_doesnt_answer_is_an_error() {
        let (base, _seen) = serve_lookup(|_| (503, "{}".into()));
        let provider = RadiotropeProvider::with_base_url(&base).unwrap();
        assert!(provider.lookup_stations(&[station_id(1)]).is_err());
        // Asked to slow down: no answer either, and one request was all
        let (base, seen) = serve_lookup(|_| (429, r#"{"error":"rate_limited"}"#.into()));
        let provider = RadiotropeProvider::with_base_url(&base).unwrap();
        assert!(provider.lookup_stations(&[station_id(1)]).is_err());
        assert_eq!(seen.lock().unwrap().len(), 1);
        // Not what was asked for
        let (base, _seen) = serve_lookup(|_| (200, "<html>Down</html>".into()));
        let provider = RadiotropeProvider::with_base_url(&base).unwrap();
        let e = provider.lookup_stations(&[station_id(1)]).unwrap_err();
        assert!(matches!(e, AppError::InvalidResponse(_)));
        // Nothing listens
        let provider = RadiotropeProvider::with_base_url("http://127.0.0.1:1/v1").unwrap();
        assert!(provider.lookup_stations(&[station_id(1)]).is_err());
    }

    #[test]
    fn categories_carry_names_and_codes() {
        let (base, _) = serve(|target| {
            let body = match target {
                "/v1/genres" => {
                    r#"{"items":[{"slug":"jazz","name":"Jazz","stations":4}],"snapshot":1}"#
                }
                "/v1/countries" => r#"{"items":[{"code":"GB","stations":9}],"snapshot":1}"#,
                "/v1/languages" => {
                    r#"{"items":[{"code":"eng","stations":8},{"code":"qqq","stations":1}],"snapshot":1}"#
                }
                "/v1/categories" => {
                    r#"{"items":[{"code":24,"name":"Jazz music","stations":18}],"snapshot":1}"#
                }
                _ => return (404, "{}".into()),
            };
            (200, body.into())
        });
        let provider = RadiotropeProvider::with_base_url(&base).unwrap();
        let all = provider.browse_categories().unwrap();
        let of = |t: CategoryType| all.iter().filter(move |c| c.category_type == t);
        let genre = of(CategoryType::Genre).next().unwrap();
        assert_eq!((genre.id.as_str(), genre.name.as_str()), ("jazz", "Jazz"));
        let country = of(CategoryType::Country).next().unwrap();
        assert_eq!(country.name, "United Kingdom");
        assert_eq!(country.code.as_deref(), Some("GB"));
        assert_eq!(country.station_count, Some(9));
        let names: Vec<&str> = of(CategoryType::Language)
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, ["English", "qqq"]);
        let kind = of(CategoryType::ProgrammeType).next().unwrap();
        assert_eq!((kind.id.as_str(), kind.name.as_str()), ("24", "Jazz music"));
        assert_eq!(kind.station_count, Some(18));
    }

    #[test]
    fn a_directory_without_programme_types_still_lists_the_rest() {
        let (base, _) = serve(|target| match target {
            "/v1/genres" => (
                200,
                r#"{"items":[{"slug":"jazz","name":"Jazz","stations":4}],"snapshot":1}"#.into(),
            ),
            "/v1/countries" | "/v1/languages" => (200, r#"{"items":[],"snapshot":1}"#.into()),
            _ => (404, "{}".into()),
        });
        let provider = RadiotropeProvider::with_base_url(&base).unwrap();
        let all = provider.browse_categories().unwrap();
        assert_eq!(all.len(), 1);
    }

    #[test]
    fn plays_are_reported_for_directory_stations_only() {
        let (base, seen) = serve(|_| (204, String::new()));
        let provider = RadiotropeProvider::with_base_url(&base).unwrap();
        let ours = Station::new("A", "http://a.test")
            .with_provider(PROVIDER_ID, Some("st_0000000000001".into()));
        provider.report_click(&ours).unwrap();
        let manual = Station::new("B", "http://b.test");
        provider.report_click(&manual).unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            ["POST /v1/stations/st_0000000000001/play"]
        );
    }

    /// Against a running directory: `RADIOTROPE_API` (default the live
    /// one), run with `cargo test -p radiotrope-app -- --ignored directory`
    #[test]
    #[ignore]
    fn directory_answers_as_the_player_expects() {
        let base = std::env::var("RADIOTROPE_API").unwrap_or(RADIOTROPE_API_URL.into());
        let provider = RadiotropeProvider::with_base_url(base).unwrap();
        let top = provider.search("", 3, 0).unwrap();
        assert!(!top.stations.is_empty());
        let next = provider.search("", 3, 3).unwrap();
        if top.has_more {
            assert!(!next.stations.is_empty());
            assert_ne!(top.stations[0].provider_id, next.stations[0].provider_id);
        }
        let first = &top.stations[0];
        let id = first.provider_id.clone().unwrap();
        let again = provider.get_station(&id).unwrap().unwrap();
        assert_eq!(again.name, first.name);
        let typo: String = first.name.chars().take(4).collect();
        assert!(!provider.search(&typo, 5, 0).unwrap().stations.is_empty());
        let categories = provider.browse_categories().unwrap();
        let country = categories
            .iter()
            .find(|c| c.category_type == CategoryType::Country)
            .unwrap();
        let in_country = provider.browse_category(country, 5, 0).unwrap();
        assert!(!in_country.stations.is_empty());
        for kind in [CategoryType::Genre, CategoryType::Language] {
            if let Some(c) = categories.iter().find(|c| c.category_type == kind) {
                let filter = StationFilter {
                    genre: (kind == CategoryType::Genre).then(|| c.name.clone()),
                    language: (kind == CategoryType::Language).then(|| c.name.clone()),
                    ..Default::default()
                };
                assert!(
                    !provider
                        .search_filtered(&filter, 5, 0)
                        .unwrap()
                        .stations
                        .is_empty(),
                    "{c:?}"
                );
            }
        }
        provider.report_click(first).unwrap();
    }

    #[test]
    fn id_shapes() {
        assert!(is_station_id("st_8k3m9qx4ab72f"));
        assert!(!is_station_id("st_8k3m9qx4ab72"));
        assert!(!is_station_id("st_8k3m9qx4ab72i"));
        assert!(!is_station_id("8k3m9qx4ab72fab"));
        assert!(is_uuid("9617a958-0601-11e8-ae97-52543be04c81"));
        assert!(!is_uuid("9617a958-0601-11e8-ae97-52543be04c8"));
        assert_eq!(slug("Drum and Bass"), "drum-and-bass");
        assert_eq!(slug(" R&B "), "r-b");
    }
}
