# vendor

Patched copies of dependencies, used through `[patch.crates-io]` in the root `Cargo.toml`. Each keeps its upstream license.

| Directory | Upstream | Change | Remove when |
|---|---|---|---|
| `i-slint-renderer-femtovg` | [i-slint-renderer-femtovg 1.19.0](https://crates.io/crates/i-slint-renderer-femtovg/1.19.0), as published on crates.io without `Cargo.lock` and `Cargo.toml.orig` (GPL-3.0-only OR Slint Royalty-free 2.0 OR Slint Software 3.0, see its `LICENSES/`) | Two changes, below | Both are in the Slint that is used: delete the directory and the `[patch.crates-io]` entry, then run `cargo update -p i-slint-renderer-femtovg` |
| `muda` | [muda 0.21.2](https://crates.io/crates/muda/0.21.2), as published on crates.io without `Cargo.lock` and `Cargo.toml.orig` (Apache-2.0 OR MIT, see its `LICENSE-*`) | One change, below | muda calls every handler itself, or only one of tray-icon and Slint uses muda: delete the directory and the `[patch.crates-io]` entry, then run `cargo update -p muda` |
| `symphonia-common` | [symphonia-common 0.6.1](https://crates.io/crates/symphonia-common/0.6.1), as published on crates.io without `Cargo.lock` and `Cargo.toml.orig` (MPL-2.0, see its `LICENSE`; every file keeps its MPL-2.0 header, and the changed file says in its header that it was changed) | One change, below | Symphonia reads an `esds` without an SLConfigDescriptor itself: delete the directory and the `[patch.crates-io]` entry, then run `cargo update -p symphonia-common`. Updating Symphonia before that: `symphonia-common/VENDORED.md` |

## Change to `symphonia-common`

**An MP4 audio track without an SLConfigDescriptor is read** (`src/mpeg/formats/mod.rs`, `ESDescriptor::read`; the lines marked `Radiotrope:`). An MP4 AAC track describes itself in an `esds` box: an ES_Descriptor that holds a DecoderConfigDescriptor (with the AudioSpecificConfig the decoder needs) and, by ISO/IEC 14496-1, an SLConfigDescriptor (tag 0x06, in MP4 always the one byte "predefined = 2"). The standard does not make it optional: the syntax of the ES_Descriptor (14496-1, "ES_Descriptor"; 7.2.6.5 in the 2010 edition) lists `SLConfigDescriptor slConfigDescr` once, without a count, where the optional descriptors are written `[0 .. 1]`, and it reserves the predefined value 2 for MP4 files. So a stream without one does not conform, and reading it is leniency, the same as FFmpeg's, whose `esds` reader looks for the ES_Descriptor and the DecoderConfigDescriptor and nothing else. Upstream refuses the whole file when the second is missing: `malformed stream: common (mp4): missing sl config descriptor`.

Encoders do leave it out. The CMAF packager of RadioMv's HLS streams (fMP4 segments, `#EXT-X-MAP`) writes `03 16 0001 00 | 04 11 40 15 … | 05 02 1190` and stops there, so none of its 14 stations played, in the player or in `radiotrope-probe`. Nothing reads the descriptor: Symphonia parses it only to check the `predefined` byte, and no decoder gets it. FFmpeg, GStreamer, browsers and Apple's players play these streams.

With the change a missing SLConfigDescriptor is logged at debug level and the track is read as if it were there. A descriptor that is present is checked as before, and a missing DecoderConfigDescriptor is still an error. `cargo test -p radiotrope fmp4` fails without the change (`an_aac_track_without_the_sl_config_is_read` and the AAC and AAC+ tests in `crates/radiotrope/src/audio/decoder.rs`).

Not fixed upstream as of Symphonia 0.6.1 and `main` on 2026-11-30, and no issue or pull request about it was found. The text of an upstream report is in the pull request that added this copy.

## Change to `muda`

**Every handler set for menu events is called** (`src/menu_event.rs`; the lines marked `Radiotrope:`). Upstream keeps the handler of the first `MenuEvent::set_event_handler` call in a `OnceLock` and silently drops every later one. Two libraries here use muda and each sets a handler: tray-icon's menu, through `tray.rs`, and Slint's winit backend for the native menu bar on macOS (`ui/platform/macos/window.slint`). The tray is made first, so Slint's handler was dropped and no item of the macOS menu bar did anything: not Quit, not a check mark (found by `scripts/macos-menu-check.sh` in CI, which chooses the items of the real menu bar).

With the change the first handler is kept as before and later ones are added to a list; an event goes to all of them. Each tells its own items by their ids (the tray's `Action::from_menu`, Slint's `window|generation|entry|type`) and ignores the rest. A program that sets one handler behaves as with upstream's muda. That is this app on Linux and Windows: only the tray sets one there (Slint would set its own for a `MenuBar` or a native context menu, and the app has neither on those systems).

The copy also has `#![allow(unused_imports, dead_code)]` at the top of `src/lib.rs`: as a path dependency its warnings are shown (cargo hides those of crates from the registry), and on Linux, where muda is built without a toolkit, it has a few.

## Changes to `i-slint-renderer-femtovg`

1. **Glyphs on whole device pixels** (`itemrenderer.rs`, `draw_glyph_run`): the fix from [slint-ui/slint#15003](https://github.com/slint-ui/slint/pull/15003), so parts of letters are no longer drawn one pixel off ([slint-ui/slint#15000](https://github.com/slint-ui/slint/issues/15000)). Upstream from Slint 1.19.1.

2. **The text layout cache is kept when the graphics context goes** (`lib.rs`, `clear_graphics_context` and `set_window_adapter`; the lines marked `Radiotrope:`). Upstream calls `text_layout_cache.clear_all()` in both. The first runs whenever the winit backend suspends the renderer, which on Wayland is every hide of the window (to the tray): Wayland can't hide a window, so it is destroyed.

   Why that is a bug: a `Text`'s `preferred-width` depends on its text only through its cache entry (the entry's tracker is what tells the binding that the text changed). Dropping the entries drops the trackers without telling the bindings, so every width computed before the hide is never computed again when the text changes later. The status chip kept the width of "Playing 2:34" for "Connecting…" (cut to "Connecting.") and for an error (cut to "Can't play…"), and was far too wide for "Stopped".

   The entries hold shaped text, no graphics resources, so nothing needs them gone; a new scale factor still clears them (`clear_if_scale_factor_changed`), and a component that is destroyed takes its own with it (`free_graphics_resources`).

   Not fixed upstream as of Slint 1.19.1 and `master` on 2026-11-25 (the Skia renderer has the same call in its `suspend`). When Slint is updated, check `clear_graphics_context` before dropping this copy. `cargo test -p radiotrope-app --bin radiotrope labels` fails without the change: it hides and shows a window drawn by FemtoVG and looks at the chips (`crates/radiotrope-app/src/labels_femtovg_test.rs`).
