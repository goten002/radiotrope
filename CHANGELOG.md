# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com),
and this project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- Updates: Help > Check for Updates, and an optional daily check, tell you when a newer version is out (a dot on Help, a row in the menu and a line in About with a link to what's new; never a pop-up). The Windows install and the AppImage can download the update, check its signature and restart into it, each on your click. Packages from a package manager (AUR) and the Raspberry Pi image never check; `RADIOTROPE_UPDATES=off|notify` turns it down anywhere. A check sends nothing but the request itself.
- `make install` for Linux (with `PREFIX` and `DESTDIR`): the programs, the launcher, icons up to 512 px, an AppStream entry for software centres, man pages, and bash, zsh and fish completions.
- Windows downloads: a portable zip for x64 and for ARM64, and one installer for both (per-user by default, optional all-users, Start Menu entry, optional desktop icon, an uninstaller that offers to delete your data), listed in WinGet as `Radiotrope.Radiotrope`. Updates come through `winget upgrade` or the player's own update.
- Windows portable mode: an empty file named `portable` next to `radiotrope.exe` keeps all settings, favorites, cache and the log in a `data` folder beside it.
- `radiotrope --quit` closes the running player, including one in the tray, and waits for it to exit. The installer uses it before an update.
- Windows: `radiotrope-cli.exe` and `radiotrope-probe.exe` get the icon and version details too, and all three name "Radiotrope" as the publisher.
- Desktop keyboard shortcuts for playback, volume, favorites, recording, search, opening a stream, and closing the window. Help > Keyboard Shortcuts (F1) lists the bindings, and menus show hints next to the corresponding commands.
- Several streams per station: a favorite keeps every stream its station has (from the directory, or added by hand in Edit Favorite, where a stream's address can be edited in place and the default picked and the order changed). The default plays; if it doesn't connect, the others are tried in order, and the line under the station says "Backup stream 2 of 3" while one plays. Search Stations lists a station's streams to pick from. The terminal player and the Scheduler fall back the same way.
- The terminal player can search the station directory and add or remove favorites shared with the Radiotrope app.
- Scheduled playback in Tools > Scheduler: start a station at a set time with a fade-in, timed recordings, and stops, once on a chosen date or weekly on chosen days, with an end time or length and their own volume. If a station hasn't started 30 seconds after its start time, the Scheduler switches to alarm mode and plays a fallback sound until stopped (on by default, per entry). A Sleep Timer in Tools and the tray stops playback after 15 minutes to 6 hours or any length up to a day in 5 minute steps, opening on the length used last time, with a fade-out, and can be restarted or stopped while it runs. A grey Timer label with a moon under the station shows the time left; a grey Scheduler label counts down the last minute before an entry and says what started for 15 seconds, or until clicked. The player must be open; it does not wake the computer.
- `radiotrope-probe`, a station checker for people and schedulers: it listens to a station for a few seconds and reports whether it is on air, its codec and format, its sound level and what is playing, as text or JSON, with monitoring-style exit codes. It is a separate download from the releases page (Linux x86_64 and aarch64, Windows x64 and ARM64), not part of any package or installer.
- AI agents over MCP: one shared player for every local agent, 24 tools (play, search, favorites, volume, recording, timer, scheduler, status), an Agents dialog with setup lines for Claude Code, Claude Desktop, Cursor and Codex, and optional network access with a token. Works with clients of every MCP version from 2024-11-05 to 2026-07-28 ("MCP 2"), side by side. The menu bar's agents chip lists each agent on its own, also when two reach the player over the network from one computer.
- Recording of the playing station to MP3, Opus or WAV, with or without the equalizer.
- Crackle Filter in Tools > Filters (Off, Light or Strong; Off by default): takes clicks and crackle out of old records on 78 rpm and vinyl stations. Light only takes clicks no music makes and leaves modern music alone; Strong also takes the fine crackle and can soften drums. Phones set it through the Remote API (`crackle_filter`).
- Song titles from ID3v1/ID3v2 tags in MP3, AAC and HLS streams when ICY gives none.
- Equalizer presets in groups, with an automatic preamp and new 40 Hz and 12 kHz shelves.
- "AAC+" label for HE-AAC stations.
- macOS: AAC+ (HE-AAC v1 and v2) stations play in full quality with the system's own decoder (AudioToolbox), with nothing to install. A stream it turns down goes to libfdk-aac if one is installed, then to the built-in AAC-LC decoder; `RADIOTROPE_AAC_DECODER=audiotoolbox|fdk|built-in` picks a decoder to compare them.
- Wave and Dot Matrix visualizer modes, visualizers coloured from the station logo, and a View menu switch to turn the visualizer off.
- System Theme in the View menu: the app follows the light or dark setting of Windows or the Linux desktop (GNOME, KDE and others, X11 or Wayland) and switches live when it changes. New installs start on it; a saved Dark or Light choice is kept.
- Station browser: logos in the list and clear errors with retry.
- A soft fog behind dark or light transparent logos that would otherwise vanish on the tile.
- Keyboard use and screen reader names for the controls, and touch support for the bubbles.
- Windows: an exe icon and version info, no console window in release, and a log file.
- A system tray icon on Windows and Linux: show or hide the window, Play/Stop, Mute, favorites, recording and Quit from its menu, middle click to play or stop. View has Show Tray Icon, Close to Tray, Minimize to Tray and Start Hidden in Tray; Quit (Ctrl+Q) is in the Open menu.
- `radiotrope-probe` names itself to stations as `RadiotropeProbe/<version>`, and a program using it as a library can set its own User-Agent with `set_user_agent`.

### Changed
- Version 0.1.0. `--version` names the program (`radiotrope 0.1.0`, not `radiotrope-app 0.1.0-dev`). Building needs Rust 1.95 or newer.
- The Linux app id is `app.radiotrope.Radiotrope` (window, launcher, icon and tray). An older hand-installed `radiotrope.desktop` should be removed. Settings and favorites stay where they were.
- AAC+ (HE-AAC) now uses the system's libfdk-aac, loaded at run time, instead of a copy built into the programs. Where the library is not installed (or is a build without HE-AAC), AAC+ stations play their AAC-LC core with the built-in decoder and show as "AAC"; the README says how to install the library. The programs no longer contain FDK AAC code, and a `system-fdk` cargo feature builds them without the loader.
- HTTPS uses rustls with the system's certificates instead of OpenSSL (Linux) and SChannel (Windows), so Linux builds no longer need or link OpenSSL.
- AAC surround streams (more than two channels) play mixed down to stereo instead of failing.
- Open > Network Stream asks for the stream URL first, and it is all a stream needs: the name, logo and country are optional. Without a name, the stream's own name is shown.
- Search Stations has Country and Genre filters, combinable with a name search. Stations > By Country is gone: pick a country in the filters instead.
- Search Stations has a new layout. The country and genre filters are always visible as pills in one row (no filters button, one click to set one); a filter that is set is tinted and has its own ✕, and Reset appears while one is set. A sort order sits at the end of that row: Best match, Name, A to Z, or Most played (offered while a name is typed). It is remembered between sessions and Reset leaves it alone. The station count moved up beside it and reads "100+ stations" while the directory has more. The footer and the subtitle are gone, and the dialog grows with the window (up to 820 x 960), so a 1080p window shows 14 stations instead of 7. A next page that fails shows its reason and Try Again in a bar under the list. In a small window with long filter names the pill row scrolls sideways. On the Raspberry Pi kiosk the dialog's fields, pills, star and menu rows are finger-sized (44 px).
- Search Stations in a wide window (1100 px or more): the filters and the order stand in a panel beside the results instead of the row of pills. Country and Genre each list the five with the most stations, set with one click (click it again to clear it), and All countries or All genres opens the whole list; Sort by lists the orders. Reset Filters clears the filters and leaves the order. A narrower window, and the Raspberry Pi's screen, keep the pills; resizing across the width keeps the filters and the order.
- Station search uses Radiotrope's own directory at api.radiotrope.app instead of radio-browser.info: typo-tolerant name search, countries, genres and languages, 256 px logos, and plays counted for its popular list. The Browse, phone Search and agent search all use it. Votes, trending and bitrate orders are gone (the phone's are treated as Most played); codec and bitrate filters for agents are checked on each page. Favorites saved from radio-browser keep playing as before.
- Licence: GPL-3.0-or-later (was MIT).
- Favorites, settings and the agent token are saved atomically with a backup, and one bad favorite no longer loses the whole file.
- Two players open at once see each other's favorite changes.
- The audio output closes while stopped, follows the default device, and reopens after a device is lost.
- Lower idle cost: fewer redraws and timer wake-ups while playing and stopped.
- Messages about the audio device and reconnects go through the standard `log` crate instead of straight to stderr. The player, the CLI and the probe print warnings and notices as before; set `RUST_LOG` (for example `RUST_LOG=radiotrope=debug`) to see more or fewer. The probe shows only warnings by default, and programs using the engine as a library choose for themselves.
- The Hum Filter finds hum where it really is, within 1 Hz of 50 or 60 Hz (old records transferred off speed carry it at 49.25 or 50.22 Hz), follows it as it drifts, and removes every harmonic that stands out, so it now catches hum under speech, a rich buzz, and hum on 78 rpm stations. Hum away from 50/60 Hz takes about 12 s to be removed. Statistics shows its frequency to a tenth ("49.3 Hz"), and the Remote API's `hum_hz` is now that number.
- Listening on a phone (Remote Control): the sound sent to the phone now follows the station's bitrate in three steps. Stations of up to 128 kbps reach the phone at 128 kbps, stations of 129 to 192 kbps at 192 kbps, and stations above 192 kbps, or whose bitrate isn't known yet (such as BBC Radio 1 at 320 kbps in its first seconds), at 256 kbps. It was 160 kbps for everything above 128, which left a trace on cymbals, "s" sounds and the width of the top end of the best stations. Each packet now carries one backup copy, of the packet before it, at every bitrate (it was two, of earlier packets): a single packet lost on Wi-Fi is still rebuilt, two lost in a row can be heard as a short gap. Listening uses about 0.25 to 0.5 Mbit/s of the home network (0.4 to 0.5 before). The log names the bitrate the phone gets, and says so if a backup copy ever doesn't fit.

### Removed
- Stations > Undo Favorites Import. The import dialog already shows what an import will do before it changes anything. Phones can still undo an import they sent.

### Fixed
- An agent that cancels a play request it is waiting on (or closes its network connection) is let go at once; the request used to wait out its full time, up to 30 seconds. The station keeps starting either way.
- HLS stations that send their audio as fragmented MP4 (fMP4, CMAF) now play when their stream leaves out a descriptor that most players never look at. All RadioMv stations were affected: they showed "Can't play this station: … missing sl config descriptor", and `radiotrope-probe` reported them as down. AAC and AAC+ play this way, and so do FLAC, Opus and MP3 in fMP4 (SomaFM's FLAC stream, for one).
- An fMP4 HLS station no longer uses more memory the longer it plays (it grew by about 2 MB an hour, also on stations that played before, such as SomaFM's), and it keeps playing when the station changes its encoding in mid-stream.
- HLS streams that keep all their segments in one file (`#EXT-X-BYTERANGE`) play each part once and in order. The whole file used to be downloaded as if it were one segment, with a bitrate in the thousands.
- The bitrate of an fMP4 HLS station counts the audio alone, without the MP4 boxes around it. A stream in a format that can't be decoded says which: "Unsupported codec: AC-3" (also E-AC-3 and DTS), not "Audio".
- HLS stations (BBC, Radio France and others) now show their bitrate: "AAC (HLS) · 320 kbps · 48 kHz · Stereo". It is measured from the stream itself, and so is the bitrate of any station whose server doesn't give one (shown after about 10 seconds of play). Phones listening and recordings set to Auto follow it.
- Statistics: the data rate no longer jumps between 0 and several thousand kbps on HLS stations, or reads double the real rate. It is now a steady average, and the tile is named "Network Rate": what the station costs to receive, a little more than the audio's bitrate.
- An HLS station that offers several qualities plays its best audio quality, not the first one listed (often the lowest).
- `radiotrope-probe`: `advertised_kbps` is filled for HLS stations from the playlist, and the new `audio.bitrate_kbps` and `audio.audio_kbps` give the audio's bitrate for every station.
- Favorite logos now update when a station changes its logo: a logo from a new address is downloaded at once, and every favorite's logo is downloaded again once a month. The old logo stays if the download fails.
- Many streaming fixes: HLS segment timeouts, plain M3U versus HLS, SHOUTcast redirects, stale HLS playlists, and reconnects after network drops.
- Logos landing on the wrong station, logo cache wipes after the id change, and caps on logo downloads.
- Recordings are finished properly at exit.
