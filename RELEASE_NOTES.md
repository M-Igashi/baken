# Bake'n Deck 4.20.1 - dependency updates

A patch release with updated dependencies and no change in what any command does. If 4.20.0 works for you, there is nothing you need from this one.

## Changes

- **SQLite 3.55.0** (from 3.54.1) through rusqlite 0.44. baken uses it only to write the OneLibrary database of `expressport --onelibrary` ([#459](https://github.com/M-Igashi/baken/pull/459)).
- serde 1.0.230, chrono 0.4.46, and walkdir 3.1.1 ([#458](https://github.com/M-Igashi/baken/pull/458)), and action-gh-release 3.0.6 in the release workflow ([#457](https://github.com/M-Igashi/baken/pull/457)).
- **Mac app build script.** `scripts/build-ffmpeg.sh`, the published build script of the ffmpeg bundled in Bake'n Deck for Mac, no longer builds `ffprobe`, which the engine has not called since 4.18.0. The app itself drops it with its next version and keeps the ffmpeg fallback ([#456](https://github.com/M-Igashi/baken/issues/456), [#460](https://github.com/M-Igashi/baken/pull/460)). The command line is not affected.

## Packages

- **Arch Linux (AUR):** since `baken-bin` 4.20.0-2 the package depends on `lame`, and `ffmpeg` is an optional dependency, as with Homebrew and winget since 4.20.0 ([#418](https://github.com/M-Igashi/baken/issues/418)).

## Upgrading

Nothing to do from 4.20.0. If you skipped 4.20.0 or earlier, read the "Upgrading" sections of the [4.20.0 release notes](https://github.com/M-Igashi/baken/releases/tag/v4.20.0) and the releases they point to.

## Library users

No API change in `baken-core` or `baken-export` since 4.20.0. `baken-export` requires rusqlite 0.44 (was 0.43); rusqlite links SQLite natively, so a crate that uses rusqlite itself has to move to 0.44 as well.
