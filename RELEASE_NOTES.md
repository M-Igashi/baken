# Bake'n Deck 4.19.0 - cdjsafe and Apple Lossless gain without ffmpeg

Steps 3 and 4 of dropping ffmpeg ([#410](https://github.com/M-Igashi/baken/issues/410)). `baken cdjsafe` and `expressport --cdjsafe` now write their MP3s with LAME's library directly, and `baken headroom` writes the gain of Apple Lossless itself. With LAME installed, no format rekordbox plays needs ffmpeg any more: it remains only as the fallback for HE-AAC and multichannel sources in `cdjsafe`, compressed WAV gain, and files baken cannot decode. Homebrew now installs LAME as well; Homebrew, winget, and the AUR still install ffmpeg until the packaging step ([#418](https://github.com/M-Igashi/baken/issues/418)). Nothing needs converting again after this release: the timing of `cdjsafe` MP3s is the same as in 4.18.0.

## Highlights

- **`cdjsafe` conversion in-process.** Sources are decoded by baken, resampled to 44.1 kHz by its own resampler, and encoded by LAME (`libmp3lame`, loaded when an MP3 is written) with the settings ffmpeg used: 320 kbps CBR, joint stereo, LAME's own `Info` frame. The cue and grid shift and its note in the file are unchanged, so MP3s and sticks made with 4.16.0 or later stay valid. A 35-track lossless playlist converts in 22.6 s against 27.4 s, and its 44.1 kHz tracks decode bit for bit like 4.18.0's output. A rekordbox analysis of click tracks from eight source formats puts every first sound where the shift says ([#415](https://github.com/M-Igashi/baken/issues/415), [#428](https://github.com/M-Igashi/baken/pull/428)).
- **One resampler on every machine.** Until now a source at another rate went through soxr when the ffmpeg build had it and through ffmpeg's default resampler otherwise, which lost 1.3 dB at 20 kHz and left aliases at -11 to -27 dB. baken's own resampler keeps tones up to 20 kHz within 0.00001 dB and aliases below -143 dB (measured from 48, 88.2, and 96 kHz), whatever is installed.
- **Tags and cover written by baken.** The MP3 gets the ID3v2.3 frames 4.18.0 wrote for each source format (ID3, Vorbis comments, MP4 atoms, RIFF `INFO`, AIFF text chunks), and the cover as a JPEG of at most 500 by 500 pixels. Two differences: the cover is now marked as the front cover (it was "other"), and a source's ID3v2.3 date keeps its day and month ([#416](https://github.com/M-Igashi/baken/issues/416)).
- **Apple Lossless gain in-process.** ALAC in `.m4a` is decoded, scaled, and encoded again by baken's own encoder, packet for packet. Every box of the file stays where it was; only the audio, its size and offset tables, and the ReplayGain items change, so the cover and all tags are kept in both layouts (`moov` first as iTunes writes it, `moov` last as ffmpeg does). Each output is decoded once more and compared before it replaces the original. Samples are within 1 LSB of 4.18.0's output, and the files are 1 to 4% smaller ([#413](https://github.com/M-Igashi/baken/issues/413), [#427](https://github.com/M-Igashi/baken/pull/427)).

## Other changes

- **32-bit Apple Lossless stays 32-bit.** Through ffmpeg a 32-bit ALAC file came back as 24-bit. Such files are common on a Mac: `afconvert` writes 32-bit ALAC from any FLAC or AIFF above 16 bits.
- **No audio lost from Apple Lossless files with uncompressed packets.** ffmpeg cannot decode an uncompressed 32-bit stereo ALAC packet, which Apple's encoder writes for passages that do not compress, and dropped it without a word: one real track lost 0.43 s in 4.18.0's headroom. Both headroom and `cdjsafe` now decode such files in full.
- **`cdjsafe` asks for LAME or ffmpeg.** Without `libmp3lame` the conversion goes through ffmpeg exactly as in 4.18.0; with neither it stops before it starts and says what to install. Sources baken does not decode whole (HE-AAC, more than two channels, formats it cannot read) use ffmpeg, and fail with the reason when it is missing.
- README and the cdjsafe reference say what uses LAME and what still uses ffmpeg.

## Installing LAME

- **Homebrew:** nothing to do, the formula now depends on `lame`.
- **Linux:** `apt install libmp3lame0`, `dnf install lame-libs`, or `pacman -S lame`.
- **Cargo or a release archive on macOS:** `brew install lame`.
- **Windows:** the archive carries no LAME library yet, so conversions keep using ffmpeg, which winget installs. A `libmp3lame.dll` next to `baken.exe` is used when there is one.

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

- `baken-core`: new `cdjsafe::set_libmp3lame(path)` (names a bundled copy of LAME's library; call it before the first conversion), `cdjsafe::lame_version()`, and `cdjsafe::check_encoder()` (passes when LAME loads or ffmpeg runs; what the CLI now calls instead of `check_ffmpeg` before a conversion). `cdjsafe::transcode` keeps its signature and return value. `headroom::gains_with_ffmpeg` is now false for the ALAC files baken takes natively (one mono or stereo track at 16, 20, 24, or 32 bits); `GainMethod` and the CSV are unchanged. `check_ffmpeg`, `Tools`, and `set_tools` are unchanged. New dependencies: `libloading` (ISC), and `image` and `jpeg-encoder`, which `baken-export` already had. The resampler, the ID3 writer, and the ALAC encoder are written in baken-core, with no new crate. A front-end that bundles only ffmpeg keeps working through the fallback.
- `baken-export`: no API change. `--cdjsafe` exports use the same native conversion.
