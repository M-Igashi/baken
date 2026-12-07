# Bake'n Deck 4.18.0 - WAV, AIFF, and FLAC gain without ffmpeg

The first two steps of dropping ffmpeg ([#410](https://github.com/M-Igashi/baken/issues/410)). `baken headroom` now writes the gain of WAV, AIFF, and FLAC itself, and `baken cdjsafe` describes source files from their own headers instead of ffprobe. A headroom run on MP3, AAC, WAV, AIFF, and FLAC no longer needs ffmpeg at all, and `cdjsafe --check` runs without it. Homebrew, winget, and the AUR still install ffmpeg: it is still used for `cdjsafe` conversion, `expressport --cdjsafe`, the gain of ALAC and compressed WAV, and as the fallback for files baken cannot decode. Nothing needs converting again after this release.

## Highlights

- **WAV and AIFF gain in place.** The samples are scaled where they lie and every other byte of the file stays as it was, in its order: `JUNK`, `fact`, `cue `, `smpl`, `acid`, vendor chunks, a plain `fmt ` header, and AIFF `NAME` chunks are no longer dropped or rewritten, and the output has the source's size. Only the ReplayGain frames of an ID3 tag, the loudness fields of a BWF v2 `bext`, and the `PEAK` values change. Covers 8 to 32-bit integer and 32/64-bit float WAV (plain or `WAVE_FORMAT_EXTENSIBLE`), AIFF, and the common AIFF-C types. Samples are within 1 LSB of what 4.17.0 wrote through ffmpeg ([#411](https://github.com/M-Igashi/baken/issues/411), [#419](https://github.com/M-Igashi/baken/pull/419)).
- **FLAC gain in-process.** FLAC is decoded, scaled, and encoded again by baken's own encoder, which follows libFLAC's level 5 (ffmpeg's default). Pictures, application blocks, cue sheets, padding, the Vorbis comments (without ReplayGain), and an ID3v2 tag in front all stay; STREAMINFO gets the new MD5 and the right sample count, also for piped encodes that said 0, which rekordbox needs before it writes its FLAC seek data. On all 654 FLACs of a real library: samples within 1 LSB of 4.17.0's output, every file passes `flac -t`, and the size is within 0.01% ([#412](https://github.com/M-Igashi/baken/issues/412), [#422](https://github.com/M-Igashi/baken/pull/422)).
- **ffmpeg only when a file needs it.** `baken headroom` no longer refuses to start without ffmpeg. Files whose gain still needs it (ALAC, compressed WAV) are listed and skipped before anything is backed up, and count as failed in the exit code; the rest are processed ([#425](https://github.com/M-Igashi/baken/pull/425)).

## Other changes

- **Source facts without ffprobe.** `cdjsafe --check`, `cdjsafe`, and `expressport --cdjsafe` read WAV, RF64, AIFF, FLAC, MPEG audio, raw ADTS, MP4, and Ogg headers themselves and decide exactly as before (checked field by field against ffprobe on 1,898 files). `--check` is faster and needs no ffmpeg. A raw ADTS stream or a VBR MP3 without a header now shows its average bitrate instead of ffprobe's estimate. A WMA, CAF, or Matroska file, which rekordbox cannot play anyway, is now "could not read" in `--check` ([#414](https://github.com/M-Igashi/baken/issues/414), [#420](https://github.com/M-Igashi/baken/pull/420)).
- **Damaged files named as such.** A file that holds no audio format baken knows (all zeros, noise) is refused with "not audio in any format baken recognises; the file may be damaged" instead of a loudnorm error, and an MPEG Layer II file named `.mp3` gets its usual message, both without running ffmpeg. Containers ffmpeg may read and baken does not (Matroska, ASF, CAF, WavPack, and the like) still go to the ffmpeg fallback ([#423](https://github.com/M-Igashi/baken/pull/423)).
- **ADPCM WAV measured natively.** Microsoft and IMA ADPCM WAV are now decoded by symphonia; their gain still goes through ffmpeg ([#417](https://github.com/M-Igashi/baken/issues/417), [#424](https://github.com/M-Igashi/baken/pull/424)).
- README says what still uses ffmpeg.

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

- `baken-core`: new `headroom::gains_with_ffmpeg(&AudioAnalysis) -> bool`, true for the files whose gain `apply` still writes through ffmpeg (ALAC, compressed WAV). `cdjsafe::SourceInfo` moved to a new module but keeps its path and fields and now derives `PartialEq`; `codec_tag` holds the MP4 fourcc or the AIFF-C compression type and is empty otherwise. `Tools::ffprobe` is no longer used and stays so `set_tools` callers compile unchanged. `check_ffmpeg`, `Tools`, and `set_tools` are otherwise unchanged; ffmpeg stays the optional fallback. New dependency: `symphonia-codec-adpcm` (MPL-2.0, through symphonia's `adpcm` feature). The FLAC encoder, its MD5, and its CRCs are written in baken-core, with no new crate.
- `baken-export`: no change.
