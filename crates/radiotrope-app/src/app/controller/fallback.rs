//! The streams of the station being played: see
//! [`radiotrope_library::fallback`] for which is tried when one doesn't
//! connect

use std::sync::{Arc, Mutex};

use radiotrope_app::data::favorites::FavoritesManager;
use radiotrope_app::data::types::Station;

use crate::app::state::AppSnapshot;

pub(super) use radiotrope_library::fallback::StreamList;

/// Gives the station at a stream address, for a start that knows only the
/// address (a scheduled entry)
pub type StationOf = Arc<dyn Fn(&str) -> Option<Station> + Send + Sync>;

/// The [`StationOf`] the controller is given: the favorite with that
/// address, with its streams as they are when the station starts (it may
/// have been edited since the entry was saved)
pub fn favorite_station(favorites: Arc<Mutex<FavoritesManager>>) -> StationOf {
    Arc::new(move |url| {
        let favorites = favorites.lock().unwrap_or_else(|e| e.into_inner());
        favorites
            .get_by_url(url)
            .map(|favorite| favorite.station.clone())
    })
}

/// Say in `state` which of `streams` is tried or playing
pub(super) fn show(streams: &StreamList, state: &mut AppSnapshot) {
    state.stream_url = Some(streams.current().to_string());
    state.stream_index = streams.index();
    state.stream_count = streams.count();
}
