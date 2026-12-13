# Bake'n Deck 4.20.0 - LAME on Windows, ffmpeg optional, and a round of export fixes

The last packaging step of dropping ffmpeg ([#410](https://github.com/M-Igashi/baken/issues/410), [#418](https://github.com/M-Igashi/baken/issues/418)): the Windows zip now carries LAME's library, and Homebrew no longer installs ffmpeg. ffmpeg stays an optional fallback for the few files baken does not handle itself. `expressport` writes several things the way rekordbox 7.3 does (custom jog image, `.mp4` file type, vocal positions, uncoloured hot loops), and `baken-core` now requires mp3rgain 3.20.0.

## Highlights

- **Windows conversions without ffmpeg.** The Windows zip has `libmp3lame-0.dll` (LAME 4.0, the version Homebrew ships) beside `baken.exe`, so `baken cdjsafe` and `expressport --cdjsafe` encode with LAME directly, as on macOS and Linux. It is built from LAME's release tarball, which is attached to this release as the source of the DLL; `LAME-COPYING.txt` in the zip is its licence, and `THIRD_PARTY_LICENSES.md` says how it was built. baken also finds the DLL when `baken.exe` is started through a symbolic link, as winget installs portable packages ([#453](https://github.com/M-Igashi/baken/pull/453)).
- **ffmpeg is optional.** The Homebrew formula depends on `lame` only. baken uses ffmpeg, when it is installed, for compressed WAV gain, `.m4a` files with more than one track, HE-AAC and multichannel `cdjsafe` sources, and measuring files its decoder cannot open (RF64, Matroska, and the like); without it those files are listed and left alone ([#454](https://github.com/M-Igashi/baken/pull/454)).
- **Custom jog image.** When rekordbox's device settings choose a custom image for the jog display, `expressport` copies `rekordbox_customimage.jpeg` into the root of the stick next to the `DEVSETTING.DAT` it copies, where rekordbox puts it. If the picture is missing from rekordbox's settings folder, the plan warns and the stick gets the setting without it. A `DEVSETTING.DAT` a player saved on the stick, and `--no-settings`, leave the stick's image alone. No player has been seen showing it yet ([#439](https://github.com/M-Igashi/baken/issues/439)).

## Other changes

- **`.mp4` tracks** get file type 3 in `export.pdb` and in OneLibrary, as rekordbox writes for an AAC file named `.mp4`; baken wrote 4, the `.m4a` value ([#435](https://github.com/M-Igashi/baken/issues/435)).
- **Vocal positions (`PVDI`)** in a copied `.2EX` are masked on the stick the way rekordbox masks them; baken copied the plain form from the local analysis ([#436](https://github.com/M-Igashi/baken/issues/436)).
- **A hot cue loop without a colour** is written as rekordbox writes it (colour code 0 with orange `FF 8C 00`) instead of the nearest menu colour ([#438](https://github.com/M-Igashi/baken/issues/438)).
- **Open Key notation** (`1m` to `12m`, `1d` to `12d`) in `Tonality` is read by `rbsort` and `expressport`: such tracks used to sort after every known key and had no key on the player ([#434](https://github.com/M-Igashi/baken/issues/434)).
- **Files of 4 GiB or more on a FAT stick** are left out at plan time with the reason, instead of failing minutes into the copy on every run ([#432](https://github.com/M-Igashi/baken/issues/432)).
- **exFAT on macOS 13.0**: `export.pdb` is written with a plain `fsync` when the volume answers the full flush with `ENOTTY`, which failed the end of an export ([#431](https://github.com/M-Igashi/baken/issues/431)).
- **A stick whose FAT driver hands out a new inode for its root after every write** (seen with macOS 15.1.1) no longer stops an export with "the stick is no longer mounted there": a mount root is compared by device number alone ([#430](https://github.com/M-Igashi/baken/issues/430)).
- **mp3rgain 3.20.0** (and id3 1.17.6). Analysis and gains are unchanged: `baken headroom` wrote byte-identical files and reports with 3.18.0 and 3.20.0 over MP3s with and without APEv2 ReplayGain items, an M4A with ReplayGain atoms, a raw ADTS `.aac`, and an HE-AAC file, which is still skipped ([#450](https://github.com/M-Igashi/baken/issues/450)).
- Docs: the headroom and DJ software pages describe the built-in lossless gain (WAV and AIFF in place, FLAC and Apple Lossless with baken's own encoders) instead of ffmpeg's.
- Dependency updates: walkdir 3.0, serde_json, getrandom, dialoguer, console, and the Rust toolchain action.

## Upgrading

- **Homebrew:** the upgrade keeps the ffmpeg you have. If nothing else needs it, `brew uninstall ffmpeg` is safe; baken then lists the rare files that needed it and leaves them alone.
- **Windows:** keep `libmp3lame-0.dll` next to `baken.exe` when you unpack the zip yourself.
- If you skipped 4.19.0 or earlier, read the "Upgrading" sections of the [4.19.0 release notes](https://github.com/M-Igashi/baken/releases/tag/v4.19.0) and the releases they point to.

## Library users

- `baken-core` requires mp3rgain 3.20.0 (was 3.17.2), so a library user gets it with the new `baken-core`. On Windows, LAME's library is also looked for beside the real executable when it was started through a symbolic link. `rbsort::parse_key` (shared with `baken-export`) accepts Open Key names. `fsname::write_atomic` treats `ENOTTY` from `F_FULLFSYNC` like `ENOTSUP`.
- `baken-export`: new `settings::CUSTOM_IMAGE`, `settings::CustomImage` (`Off`, `Copy(PathBuf)`, `Missing`), and `settings::custom_image`; new public fields `Plan::custom_image` and `Report::custom_image_written` (a front-end should warn on `CustomImage::Missing`, as the CLI does). Code that builds `Plan` or `Report` with a struct literal must add them. New `anlz::pvdi` and `pdb::rows::FILE_TYPE_MP4`.
