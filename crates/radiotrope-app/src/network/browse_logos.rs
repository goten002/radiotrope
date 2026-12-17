//! Logos for the station browser
//!
//! Each logo is downloaded once, shrunk to a small PNG and kept in its own
//! disk cache, keyed by the logo URL. The browser only decodes the logos
//! of the rows on screen, so memory stays flat however long the list is.

use crate::data::cache::{decode_logo, ImageCache};
use crate::data::types::url_to_id;
use crate::network::failed_logos::FailedLogos;
use crate::network::LogoService;

/// Logos not shown for this long are removed from disk (at startup and
/// once a day)
pub const UNUSED_AFTER: std::time::Duration = std::time::Duration::from_secs(90 * 24 * 60 * 60);

/// The most the browser's logos may take on disk: past it, the ones shown
/// longest ago are removed (at startup and once a day)
pub const MAX_BYTES: u64 = 150 * 1024 * 1024;

/// Size the favorites list keeps its logos at (2x its 40px tiles, for
/// HiDPI screens). Search rows get theirs at the exact size instead (see
/// [`row_logo_px`]).
pub const ROW_LOGO_SIZE: u32 = 80;

/// A row's logo tile, in logical pixels
pub const ROW_LOGO_TILE: f32 = 40.0;

/// The size a row's logo is decoded at for a window's scale factor (zoom
/// included): the tile's size in device pixels, so it is drawn without
/// being scaled. 40 at 1x, 60 at 1.5x, 80 at 2x.
pub fn row_logo_px(scale: f32) -> u32 {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    ((ROW_LOGO_TILE * scale).round() as u32).clamp(1, crate::data::cache::LOGO_MAX_SIZE)
}

/// RGBA pixels with width and height
pub type Rgba = (Vec<u8>, u32, u32);

pub struct BrowseLogos {
    cache: ImageCache,
    /// Logo URLs that failed lately, so scrolling past them doesn't retry.
    /// A network drop is forgotten after a while; a refused or broken logo
    /// is kept for the session.
    failed: FailedLogos,
}

impl BrowseLogos {
    /// The cache under the app's cache folder (see [`ImageCache::open`]
    /// for when that can't be created)
    pub fn open() -> Self {
        Self::with_cache(ImageCache::open("browse-logos"))
    }

    pub fn with_cache(cache: ImageCache) -> Self {
        Self {
            cache,
            failed: FailedLogos::new(),
        }
    }

    /// The cached PNG for a logo URL, without any network request
    pub fn cached_png(&self, logo_url: &str) -> Option<Vec<u8>> {
        self.cache.get(&url_to_id(logo_url))
    }

    /// Remove logos not shown for [`UNUSED_AFTER`]
    pub fn remove_unused(&self) -> usize {
        self.cache.remove_unused(UNUSED_AFTER)
    }

    /// Remove the logos shown longest ago until the cache takes no more
    /// than [`MAX_BYTES`]
    pub fn trim_to_size(&self) -> usize {
        self.cache.trim_to_size(MAX_BYTES)
    }

    /// A logo shrunk to `size` for a browser row, on its fog when it needs
    /// one ([`row_rgba_shown`]): from the disk cache, else downloaded,
    /// shrunk and cached. `None` when it can't be had.
    pub fn row_logo(&self, service: &LogoService, logo_url: &str, size: u32) -> Option<Rgba> {
        let png = self.logo_png(service, logo_url)?;
        self.decoded(logo_url, &png, size)
    }

    /// A logo shrunk to `size` for a browser row, from the disk cache only:
    /// nothing is downloaded (the list is flying past). `None` when it
    /// isn't cached.
    pub fn row_logo_if_cached(&self, logo_url: &str, size: u32) -> Option<Rgba> {
        if logo_url.is_empty() || self.failed.has_failed(logo_url) {
            return None;
        }
        let key = url_to_id(logo_url);
        let png = self.cache.get(&key)?;
        self.cache.touch(&key);
        self.decoded(logo_url, &png, size)
    }

    /// A cached PNG decoded to `size`, as a row shows it. One that fails
    /// to decode isn't kept.
    fn decoded(&self, logo_url: &str, png: &[u8], size: u32) -> Option<Rgba> {
        let key = url_to_id(logo_url);
        let logo = row_rgba_shown(png, size);
        match logo {
            Some(_) => self.failed.clear(logo_url),
            None => {
                // A cached one that fails to decode isn't kept
                self.cache.delete(&key);
                self.failed.record_unusable(logo_url);
            }
        }
        logo
    }

    /// A logo as the cache keeps it (a PNG thumbnail): from the disk cache,
    /// else downloaded, shrunk and cached. `None` when it can't be had.
    pub fn logo_png(&self, service: &LogoService, logo_url: &str) -> Option<Vec<u8>> {
        if logo_url.is_empty() || self.failed.has_failed(logo_url) {
            return None;
        }
        let key = url_to_id(logo_url);
        let png = match self.cache.get(&key) {
            Some(png) => {
                self.cache.touch(&key);
                png
            }
            None => match service.fetch_raw(logo_url) {
                Ok(data) => match self.cache.put_thumbnail(&key, &data) {
                    Some(png) => png,
                    // Not an image we can show (a web page, say)
                    None => {
                        self.failed.record_unusable(logo_url);
                        return None;
                    }
                },
                Err(e) => {
                    self.failed.record(logo_url, &e);
                    return None;
                }
            },
        };
        Some(png)
    }

    #[cfg(test)]
    fn has_failed(&self, logo_url: &str) -> bool {
        self.failed.has_failed(logo_url)
    }
}

/// Decode a cached PNG to the favorites list's size, [`ROW_LOGO_SIZE`]
pub fn row_rgba(png: &[u8]) -> Option<Rgba> {
    row_rgba_at(png, ROW_LOGO_SIZE)
}

/// Decode a cached PNG to no larger than `size` (a smaller one keeps its
/// size)
pub fn row_rgba_at(png: &[u8], size: u32) -> Option<Rgba> {
    let rgba = fit(&decode_logo(png).ok()?, size);
    let (w, h) = rgba.dimensions();
    Some((rgba.into_raw(), w, h))
}

/// Decode a cached PNG as a Search row shows it: no larger than `size`,
/// and on its fog when it needs one
/// ([`with_backdrop`](crate::visual::with_backdrop)). Whether it needs one
/// is judged on its [`ROW_LOGO_SIZE`] copy whatever `size` is, as in the
/// favorites list and the header: a smaller copy has more outline for its
/// area and would be judged differently, so a logo could get a fog on a
/// 1x screen and none on a 2x one.
pub fn row_rgba_shown(png: &[u8], size: u32) -> Option<Rgba> {
    let img = decode_logo(png).ok()?;
    let shown = fit(&img, size);
    let (w, h) = shown.dimensions();
    // No second copy when this one is the judged size, or the logo has
    // nothing see-through (no fog then, whatever the size)
    if size == ROW_LOGO_SIZE || !img.color().has_alpha() {
        return Some(crate::visual::with_backdrop(shown.into_raw(), w, h));
    }
    let judge = fit(&img, ROW_LOGO_SIZE);
    Some(crate::visual::with_backdrop_judged_on(
        judge.as_raw(),
        judge.width(),
        shown.into_raw(),
        w,
        h,
    ))
}

/// `img` as pixels, shrunk to fit `size` when it is larger
fn fit(img: &image::DynamicImage, size: u32) -> image::RgbaImage {
    if img.width() > size || img.height() > size {
        img.thumbnail(size, size).to_rgba8()
    } else {
        img.to_rgba8()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp() -> (BrowseLogos, LogoService, std::path::PathBuf) {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "radiotrope_browse_logos_{}_{}",
            std::process::id(),
            n
        ));
        let logos = BrowseLogos::with_cache(ImageCache::with_dir(dir.join("browse")).unwrap());
        let service =
            LogoService::with_cache(ImageCache::with_dir(dir.join("fav")).unwrap()).unwrap();
        (logos, service, dir)
    }

    fn png(size: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(size, size, image::Rgba([1, 2, 3, 255]));
        let mut out = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn cached_logo_is_shrunk_to_row_size_without_network() {
        let (logos, service, dir) = temp();
        // An unreachable URL: only the cache can answer
        let url = "http://logo.invalid/big.png";
        logos
            .cache
            .put_thumbnail(&url_to_id(url), &png(400))
            .unwrap();

        let (rgba, w, h) = logos.row_logo(&service, url, ROW_LOGO_SIZE).unwrap();
        assert_eq!((w, h), (ROW_LOGO_SIZE, ROW_LOGO_SIZE));
        assert_eq!(rgba.len(), (w * h * 4) as usize);
        assert!(logos.cached_png(url).is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn small_logo_keeps_its_size() {
        let (logos, service, dir) = temp();
        let url = "http://logo.invalid/small.png";
        logos
            .cache
            .put_thumbnail(&url_to_id(url), &png(32))
            .unwrap();
        let (_, w, h) = logos.row_logo(&service, url, 40).unwrap();
        assert_eq!((w, h), (32, 32));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_page_instead_of_a_logo_is_remembered() {
        use crate::network::test_http::{ok, serve};
        let (logos, service, dir) = temp();
        let server = serve(ok(b"<html>Not here</html>", true), Duration::ZERO);
        let url = format!("{server}/favicon.ico");
        assert!(logos.row_logo(&service, &url, 40).is_none());
        assert!(logos.has_failed(&url));
        assert!(logos.cached_png(&url).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_logo_is_remembered_and_empty_url_skipped() {
        let (logos, service, dir) = temp();
        assert!(logos.row_logo(&service, "", 40).is_none());
        let url = "http://logo.invalid/missing.png";
        assert!(logos.row_logo(&service, url, 40).is_none());
        assert!(logos.has_failed(url));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn row_logos_are_decoded_at_the_tiles_device_pixel_size() {
        assert_eq!(row_logo_px(1.0), 40);
        assert_eq!(row_logo_px(1.5), 60);
        assert_eq!(row_logo_px(2.0), 80);
        // A zoom on top of the display's scale
        assert_eq!(row_logo_px(1.15), 46);
        assert_eq!(row_logo_px(1.25 * 1.15), 58);
        // Nonsense from a platform: as at 1x
        assert_eq!(row_logo_px(0.0), 40);
        assert_eq!(row_logo_px(f32::NAN), 40);

        // The disk keeps one file whatever the size: each scale decodes
        // its own size from it
        let (logos, service, dir) = temp();
        let url = "http://logo.invalid/scaled.png";
        logos
            .cache
            .put_thumbnail(&url_to_id(url), &png(400))
            .unwrap();
        for (scale, side) in [(1.0, 40), (1.5, 60), (2.0, 80)] {
            let (rgba, w, h) = logos.row_logo(&service, url, row_logo_px(scale)).unwrap();
            assert_eq!((w, h), (side, side), "at {scale}x");
            assert_eq!(rgba.len(), (side * side * 4) as usize);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A see-through logo: a big red mark and a black block beside it,
    /// which the dark tile hides
    fn marked_png() -> Vec<u8> {
        let img = image::RgbaImage::from_fn(256, 256, |x, y| {
            if (8..208).contains(&x) && (8..184).contains(&y) {
                image::Rgba([220, 30, 30, 255])
            } else if (192..252).contains(&x) && (192..252).contains(&y) {
                image::Rgba([0, 0, 0, 255])
            } else {
                image::Rgba([0, 0, 0, 0])
            }
        });
        let mut out = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn a_row_logo_gets_the_same_fog_at_every_scale() {
        let png = marked_png();
        // The block's outline is too small a share of the logo at the
        // favorites list's size for a fog, but not at 40 or 60 pixels:
        // judged at its own size, the row would get one at 1x and 1.5x
        let fogged = |size: u32| {
            let (rgba, w, h) = row_rgba_at(&png, size).unwrap();
            crate::visual::logo_backdrops(&rgba[..(w * h * 4) as usize], w as usize) != (None, None)
        };
        assert!(!fogged(ROW_LOGO_SIZE));
        assert!(fogged(40) && fogged(60), "the logo tells the sizes apart");
        // As shown: no fog at any scale (a fog leaves nothing see-through)
        for size in [40, 46, 60, ROW_LOGO_SIZE, 120] {
            let (rgba, w, h) = row_rgba_shown(&png, size).unwrap();
            assert_eq!((w, h), (size, size));
            assert_eq!(rgba[3], 0, "no fog at {size} px");
        }
    }

    #[test]
    fn a_logo_only_from_the_cache_never_asks_the_network() {
        use crate::network::test_http::{ok, serve_counted};
        let (logos, service, dir) = temp();
        let (server, connections) = serve_counted(ok(&png(64), true), Duration::ZERO);
        let url = format!("{server}/logo.png");
        // Not cached: nothing, not asked for, and nothing held against it
        assert!(logos.row_logo_if_cached(&url, 40).is_none());
        assert_eq!(connections.load(Ordering::SeqCst), 0);
        assert!(!logos.has_failed(&url));
        assert!(logos.cached_png(&url).is_none());
        // Once downloaded, the cache answers
        assert!(logos.row_logo(&service, &url, 40).is_some());
        let (_, w, h) = logos.row_logo_if_cached(&url, 40).unwrap();
        assert_eq!((w, h), (40, 40));
        let _ = std::fs::remove_dir_all(dir);
    }
}
