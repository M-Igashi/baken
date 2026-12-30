# Bake'n Deck 4.21.0 - damaged files stay in time, OneLibrary history, and full sticks

A damaged spot in an audio file no longer moves the grid and cues of everything after it, `expressport` keeps the play history of OneLibrary players, and a re-export onto a nearly full stick is no longer refused for space it does not need.

## Highlights

- **Damaged audio stays in time.** When part of a file could not be decoded, `baken cdjsafe` and the waveforms `expressport --generate-analysis` computes left that part out, so the rest played too early for its grid and cues: by 0.26 s for ten damaged MP3 frames. That part is now silence of the same length, and the report lists the files it happened in. Files without damage convert as before ([#467](https://github.com/M-Igashi/baken/issues/467)).
- **Play history from OneLibrary players.** `expressport` carried over only the history in `export.pdb`. A set recorded in `exportLibrary.db` alone was erased by the next export. It is now carried over too, a set found in both libraries comes out once, and `--onelibrary` writes the history into the new `exportLibrary.db` as well. If the old one cannot be read, the plan warns before anything is replaced. This has not been tried with history from a real OneLibrary player yet, so reports are welcome ([#468](https://github.com/M-Igashi/baken/issues/468)).
- **Re-exports onto a nearly full stick.** The space estimate counted files that are already on the stick and are not written again. With 3,221 tracks, 100 of them new, it asked for 1.2 GB; it now asks for 98.5 MB. macOS's `._` files are also removed before `export.pdb` is written, and when the stick fills up during the run, so the next run has room. Thanks to @freerider197 for the report and the analysis ([#465](https://github.com/M-Igashi/baken/issues/465)).

## Other changes

- **Artwork on OneLibrary players.** On a stick rekordbox has exported to for a long time, the artwork file OneLibrary names can hold another track's cover. With `--onelibrary --artwork`, `expressport` now makes it match the one `export.pdb` names ([#470](https://github.com/M-Igashi/baken/issues/470)).
- **Order of plays.** The upper half of a history entry's position may hold an on-air flag. Plays are now ordered by the lower half alone, and the upper half is kept when a history is carried over. No stick with that flag has been seen, and nothing changes without it ([#433](https://github.com/M-Igashi/baken/issues/433)).
- **Dependencies:** mp3rgain 3.20.3 (from 3.20.0) with no change in analysis or gains, quick-xml 0.43, libc 0.2.192, and action-gh-release 3.1.0 in the release workflow.

## Upgrading

- `expressport --cdjsafe` keeps an MP3 that is already on the stick while it still fits its source, including one made from a damaged file by an earlier version. If you know that a source file is damaged, delete its MP3 from the stick and export again. `baken cdjsafe` converts every track on each run, so running it again is enough.
- If you skipped 4.20.0 or earlier, read the "Upgrading" sections of the [4.20.0 release notes](https://github.com/M-Igashi/baken/releases/tag/v4.20.0) and the releases they point to.

## Library users

- `baken-core`, incompatible: `decode::decode_with` returns `(Codec, Option<DecodeErrors>)` instead of `Codec`, and passes silence to the sink for a packet that does not decode. `cdjsafe::transcode` returns `Transcoded { shift, errors }` instead of the shift alone. New public field `cdjsafe::Report::damaged`.
- `baken-export`: new public fields `Plan::onelibrary_unreadable` and `Report::damaged`. A front-end should show both, as the CLI does. Code that builds these structs with a literal must add them. `Plan::player_history` now includes the history of the stick's `exportLibrary.db`. `pdb::history` still reads `export.pdb` only, but finds artist names in the row form that rekordbox 7.3 is reported to write ([#469](https://github.com/M-Igashi/baken/issues/469)).
