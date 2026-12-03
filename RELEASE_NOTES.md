# Bake'n Deck 4.16.0 - Sticks that rekordbox 7.3 syncs, and MP3 header frames read the way rekordbox reads them

A minor release for `baken expressport` and `baken cdjsafe`. rekordbox 7.3 now syncs the two libraries on a stick, and a stick `expressport` wrote could come out of that sync with an empty OneLibrary; that is fixed. MP3s get rekordbox's own `PVBR` and the timing rekordbox gives them, which moves some `cdjsafe` MP3s by 26 ms. Both library crates change their API (see Library users).

**If you made MP3s with `baken cdjsafe` 4.15.x and ffmpeg 9.0 or older (Bake'n Deck for Mac included), read "Upgrading from 4.15.x" below.**

## Highlights

- **Sticks that rekordbox 7.3 has synced.** rekordbox 7.3, released on 2026-12-03, syncs the Device Library (`export.pdb`) and OneLibrary (`exportLibrary.db`) on every stick connected to it and keeps a third file beside them, `exportSyncCore.db`, a copy of the library as last synced. `expressport` replaced `export.pdb` and removed rekordbox's OneLibrary and `exportExt.pdb` (as since 4.0, [#208](https://github.com/M-Igashi/baken/issues/208)) but left that file, and on the next visit rekordbox 7.3 wrote an empty OneLibrary onto the stick without a message: no tracks, no playlists, no history, while `export.pdb` still held the export. `exportSyncCore.db` with its `-wal` and `-shm` now goes together with the other files, after `export.pdb` is written, also with `--onelibrary`. Checked on a real stick with rekordbox 7.3.0: without the file rekordbox shows "You're all set" and builds a complete OneLibrary from the new `export.pdb` (tracks, playlists, the player's history, artwork), and a stick written with `--onelibrary` is taken without the conflict screen ([#403](https://github.com/M-Igashi/baken/pull/403), [#402](https://github.com/M-Igashi/baken/issues/402)).
- **MP3s the way rekordbox reads them.** rekordbox decides twice, by two different rules, whether the `Xing` or `Info` frame in front of an MP3's audio is a frame. It counts the frame in the analysis's `PVBR` section when byte 3 of its header (channel mode, copyright, original, emphasis) equals the next frame's, and plays it as a frame of silence, which moves the waveform, the grid, and the cues, when its channel mode alone equals the next frame's. Neither rule looks at the tag name, the encoder, or the LAME tag. Settled with 15 single-bit variants of one file that rekordbox 7.2.20 analysed and checked on 520 MP3s of a real library. `--generate-analysis` now writes rekordbox's `PVBR` for MP3 (its frame count and seek index equal rekordbox's on all 535 files) and decodes MP3s by the playing rule; `cdjsafe` gives every MP3 it makes a header frame rekordbox plays and counts, whatever ffmpeg wrote, and uses the playing rule for the source's lead; `expressport --cdjsafe` counts the header frame in `PVBR`. That the players decode the header frame the way rekordbox's analysis does is inferred, not measured on one. Thanks to @freerider197 for the report and the first measurements, co-author of the change ([#401](https://github.com/M-Igashi/baken/pull/401), closes [#400](https://github.com/M-Igashi/baken/issues/400)).

## Other changes

- The plan's note about rekordbox's OneLibrary on a stick now says that rekordbox 7.3 or later builds one from the new `export.pdb` when the stick is connected to it, and that `--onelibrary` writes one now ([#403](https://github.com/M-Igashi/baken/pull/403)).
- `scripts/build-ffmpeg.sh`, the published build script of the ffmpeg Bake'n Deck for Mac bundles, passes the minimum macOS to the linker and keeps each library's linked install name; it is in no crate and no release archive ([#395](https://github.com/M-Igashi/baken/pull/395)).
- Documentation: the supported macOS and iOS versions of the apps ([#396](https://github.com/M-Igashi/baken/pull/396)), and Bake'n Rec for iPhone with its call for testers on other mixers ([#399](https://github.com/M-Igashi/baken/pull/399)).
- Dependencies: anyhow 1.0.105, clap 4.6.9, walkdir 2.5.1 ([#398](https://github.com/M-Igashi/baken/pull/398)), and cookie 0.18.3 in `Cargo.lock` for Dependabot alert GHSA-8wcq-xq25-7fhm; cookie is only reachable through an optional `ureq` feature baken does not enable, so it was never built into baken ([#404](https://github.com/M-Igashi/baken/pull/404)). CI: actions/dependency-review-action 5.0.1 ([#397](https://github.com/M-Igashi/baken/pull/397)).

## Upgrading from 4.15.x

- **MP3s made by `baken cdjsafe` 4.15.x** play 26 ms earlier than their cues and beat grid when ffmpeg 9.0 or older made them (the ffmpeg in Bake'n Deck for Mac 1.5.0 is 9.0.1, as are most Linux distributions' builds), and also when the source was a VBR MP3 or an MP3 written by such an ffmpeg. To fix them in rekordbox: run `baken cdjsafe` again, import the new XML, and run **Analyze Track** on the new files. MP3s copied because they were already 320 kbps CBR are fine.
- **`expressport --cdjsafe`** needs nothing from you: the next run converts again the stick MP3s whose timing changed and keeps the rest.
- **A stick `expressport` 4.15.2 or earlier wrote and rekordbox 7.3 then synced** may carry an empty OneLibrary, which a OneLibrary player (CDJ-3000X, XDJ-AZ, OPUS-QUAD, OMNIS-DUO) shows as an empty library. Export to it again with 4.16.0, and connect it to rekordbox 7.3 or use `--onelibrary`.

## Upgrading from 4.14.0 or earlier

4.15.0 moved the cues and beat grid of MP3s made by `cdjsafe` onto the beat and fixed `expressport --prune` on Windows; read "Upgrading from 4.14.0 or earlier" in the [4.15.0 release notes](https://github.com/M-Igashi/baken/releases/tag/v4.15.0) as well as the section above.

## Upgrading from 4.11.0 or earlier

4.12.0 made `baken headroom` and `baken expressport` exit with 1 when a file or track failed, removes ReplayGain tags from files whose gain changed, and never replaces a backup. If you skipped it, read "Upgrading from 4.11.0" in the [4.12.0 release notes](https://github.com/M-Igashi/baken/releases/tag/v4.12.0).

## Upgrading from 4.6.1 or earlier

4.7.0 fixed clicks in AAC files encoded with FDK-AAC and skips HE-AAC. An FDK-AAC file that an earlier version processed keeps its clicks after another run; restore it from a `--backup` copy or its source first. The [4.7.0 release notes](https://github.com/M-Igashi/baken/releases/tag/v4.7.0) have the details.

## Upgrading from 4.5.0

4.6.0 changed where `cdjsafe` puts a single nested playlist in its output XML and made `--playlist` optional; the [4.6.0 release notes](https://github.com/M-Igashi/baken/releases/tag/v4.6.0) have the details.

## Upgrading from 4.4.0 or earlier

4.5.0 renamed files on the stick the way rekordbox names them and replaces audio that changed since the last export. If you skipped it, read "Sticks written by an earlier version" in the [4.5.0 release notes](https://github.com/M-Igashi/baken/releases/tag/v4.5.0) before you export to a stick an earlier version wrote.

## Library users

- `baken-core`: new `cdjsafe::{HeaderFrame, header_frame, lead_samples, shift_for}`. `cdjsafe::transcode` and `decode::decode_with` keep their signatures and follow the rules above.
- `baken-export`:
  - `ONELIBRARY_FILES` is `[&str; 7]` (was `[&str; 4]`) and lists `exportSyncCore.db`, `exportSyncCore.db-wal`, and `exportSyncCore.db-shm`; `Plan::onelibrary_files` and the `Report` counts include them.
  - `anlz::rewrite::Mp3Audio` is no longer `Copy`; it gains `header: Option<HeaderFrame>`, `seek: Option<Box<[u32]>>`, `counted_frames()`, and `pvbr()`. Code that builds it with a struct literal needs the new fields.
  - `anlz::rewrite::set_cbr_pvbr(file, audio_frames)` is now `set_pvbr(file, &Mp3Audio)`, and `anlz::generate::assemble::pvbr` takes `Option<&Mp3Audio>` instead of `Option<u32>`.
