# Bake'n Deck 4.17.0 - The players' play history, read back with its tracks

A minor release for the library crates. `baken-export` can now read back the play history a player recorded on a stick, play by play, with each track's title, artist, path, and length. Bake'n Deck for Mac uses it to name the tracks of a set recorded with Bake'n Rec. The `baken` command line does not change.

## Highlights

- **Play history, read back.** A CDJ writes every track it plays from a stick into that stick's `export.pdb`. `expressport` has carried that history into new exports since 4.11.0 ([#286](https://github.com/M-Igashi/baken/issues/286)), and a library can now read it too: `pdb::history` returns the history lists in id order (`HISTORY 001`, ...), each with its plays in the order the player recorded them. The title, artist, stick path, and length of each play come from the stick's own track and artist rows, so it works on sticks rekordbox exported as well as on baken's. A play whose track row is gone stays in its place as an empty entry. The rows hold the order of the plays only; neither the time of a play nor the player is stored. Checked on a stick rekordbox exported and a CDJ-2000NXS2 played: all 24 plays resolve ([#408](https://github.com/M-Igashi/baken/pull/408)).

## Other changes

- Dependencies: mp3rgain 3.18.0 (translations for its GUI; the gain it applies and its library API are unchanged), clap, and Cargo.lock ([#407](https://github.com/M-Igashi/baken/pull/407)). CI: softprops/action-gh-release 3.0.5 ([#406](https://github.com/M-Igashi/baken/pull/406)).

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

- `baken-export`: new `pdb::history(pdb: &[u8]) -> Vec<HistoryList>`, with `HistoryList { name, plays: Vec<Option<HistoryTrack>> }` and `HistoryTrack { title, artist, path, duration }` (length in seconds). Additive; nothing else changes. Artist rows are read in both of rekordbox's layouts (subtype 0x60 and 0x64).
- `baken-core`: no change.
