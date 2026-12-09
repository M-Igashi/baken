# baken-core

Library behind [Bake'n Deck](https://github.com/M-Igashi/baken) (`baken`), the rekordbox → CDJ prep toolkit. It exposes the three workflows without any terminal UI so that front-ends (the `baken` CLI, the Mac app) can share one implementation:

- `headroom`: LUFS / True Peak analysis and gain application (MP3/AAC natively via mp3rgain, lossless formats exactly via ffmpeg; nothing is re-encoded)
- `rbsort`: in-place key + BPM sort of playlists in an exported rekordbox XML
- `cdjsafe`: playlist transcode to 320 kbps CBR MP3 with cues and beatgrid carried over into a new XML, and `cdjsafe::check`, a read-only report of what a pre-NXS2 player, a CDJ-2000NXS2 and a CDJ-3000 do with every track of that playlist, going by Pioneer's operating instructions

`headroom` also splits the analysis in two for callers that cache: `headroom::measure` decodes the file once (symphonia, with mp3rgain's BS.1770-4 analyzer for loudness and True Peak; ffmpeg `loudnorm` as the fallback for anything symphonia cannot open) and returns a `Measurement` (loudness, True Peak, bitrate, codec) that does not depend on any setting, and `headroom::decide` turns a measurement into the gain proposal for a given ceiling and `GainMode` without touching the file. `headroom::analyze` is the two in sequence.

`cdjsafe` encodes with LAME, loading `libmp3lame` at run time (`cdjsafe::set_libmp3lame` points at a bundled copy, `cdjsafe::check_encoder` says whether an MP3 can be written). ffmpeg is the fallback where the native paths stop: looked up on `PATH` by default, or set with `baken_core::set_tools`. Long-running operations take a `Progress` callback and a `CancelToken`.
