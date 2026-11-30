# This copy of symphonia-common

symphonia-common 0.6.1 as published on crates.io (without `Cargo.lock`, `Cargo.toml.orig` and cargo's own files), with one change by the Radiotrope project. It replaces the crates.io one for every Symphonia crate through `[patch.crates-io]` in the root `Cargo.toml`. License: MPL-2.0, as upstream (`LICENSE`); every file keeps its header.

## The change

`src/mpeg/formats/mod.rs`, `ESDescriptor::read`: an ES descriptor without an SLConfigDescriptor is read, not refused with "common (mp4): missing sl config descriptor". The file's header says so, and the lines are marked `Radiotrope:`. Why, and what it fixes: `../README.md`.

To see it: `diff -r` against the unpacked `symphonia-common-0.6.1.crate` shows this file alone.

## When Symphonia is updated

Cargo uses this copy only while its version fits what the Symphonia crates ask for (`symphonia-common = "0.6.1"`, so any 0.6.x from 0.6.1 on, as long as this copy's version is the newest that fits). A Symphonia that asks for a newer symphonia-common gets the one from crates.io, with a warning from cargo that the patch was not used, and RadioMv and stations like it stop playing. `cargo test -p radiotrope fmp4` fails then (`an_aac_track_without_the_sl_config_is_read`), so CI catches it.

1. Check whether the new symphonia-common still has `missing sl config descriptor` in `src/mpeg/formats/mod.rs`. If not, upstream reads such tracks itself: delete this directory and the `symphonia-common` line under `[patch.crates-io]`, run `cargo update -p symphonia-common`, and take the entry out of `../README.md` and `THIRD-PARTY-LICENSES`.
2. Otherwise replace this directory with the new version as published (unpack the `.crate` file from crates.io, leave out `Cargo.lock`, `Cargo.toml.orig`, `.cargo_vcs_info.json` and `.cargo-ok`), make the change again (the header note and the `Radiotrope:` lines), keep this file, and update the version here, in `../README.md`, in `THIRD-PARTY-LICENSES` and in the comment in the root `Cargo.toml`.
3. Run `cargo update -p symphonia-common`, then check `Cargo.lock`: one `symphonia-common` entry, without a `source` line.
4. Run `cargo test -p radiotrope fmp4`.
