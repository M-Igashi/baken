//! Device export for Bake'n Deck (`baken expressport`).
//!
//! Writes a rekordbox-compatible USB export from `collection.xml` and the
//! analysis files rekordbox keeps locally, without touching rekordbox's
//! database. Two phases like `cdjsafe`: [`plan`] resolves everything without
//! writing, [`export`] writes.

pub mod anlz;
pub mod artwork;
pub mod browse;
pub mod build;
pub mod collection;
mod error;
pub mod layout;
pub mod mytags;
pub mod onelibrary;
pub mod pdb;
pub mod settings;
mod sqlcipher;
pub mod volume;

pub use error::{Error, Result};

use anlz::flac;
use anlz::generate;
use anlz::generate::Measured;
use anlz::hash::AnlzSlots;
use anlz::locate::{read_optional, AnlzIndex, Entry};
use anlz::rewrite::{self, FileKind, Mp3Audio};
use anlz::section::AnlzFile;
use anyhow::Context as _;
use baken_core::cdjsafe::Transcoded;
use baken_core::headroom::DecodeErrors;
use baken_core::{fsname, CancelToken, Progress};
use build::DeviceTrack;
use collection::Library;
pub use layout::Root;
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Condvar, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub xml: PathBuf,
    pub device: PathBuf,
    /// `Folder/Name` paths; empty means every TrackID playlist.
    pub playlists: Vec<String>,
    /// Empty means rekordbox's default locations on this machine.
    pub anlz_roots: Vec<PathBuf>,
    pub settings_dir: Option<PathBuf>,
    /// Write no My Settings, so the player keeps its own.
    pub no_settings: bool,
    /// Defaults to the device directory name.
    pub device_name: Option<String>,
    /// Transcode every track to 320 kbps CBR MP3 and reuse the source analysis.
    pub cdjsafe: bool,
    /// Compute the analysis files from the audio for tracks rekordbox never
    /// analysed, instead of leaving them out (issue #147).
    pub generate_analysis: bool,
    /// Delete audio and analysis on the stick that this export does not reference.
    pub prune: bool,
    /// Also write OneLibrary (`exportLibrary.db`), which the CDJ-3000X,
    /// XDJ-AZ, OPUS-QUAD and OMNIS-DUO read instead of `export.pdb` (issue
    /// #139). Without it, a OneLibrary on the stick is removed (issue #208).
    pub onelibrary: bool,
    /// Put the picture embedded in each audio file on the stick as artwork
    /// (issue #235): four small JPEG files per track.
    pub artwork: bool,
    /// A My Tags file (issue #281, format in [`mytags`]): its tags go into
    /// `exportExt.pdb` and, with `onelibrary`, into OneLibrary.
    pub my_tags: Option<PathBuf>,
    /// A browse file (issue #311, format in [`browse`]): the categories a
    /// player lists and the keys it sorts by, in place of the stick's.
    pub browse: Option<PathBuf>,
}

/// Why [`plan`] left a track out. `Display` gives the English sentence the
/// CLI prints; a caller with its own wording matches on the variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    /// A playlist refers to a TrackID the collection does not have.
    NotInCollection,
    /// The file the XML names is not there, and the stick holds no copy.
    SourceMissing(PathBuf),
    /// No rekordbox analysis for the file, and no `generate_analysis`.
    NoAnalysis,
    /// An analysis exists for the file name, but its beat grid is not the
    /// XML's (issue #180).
    AnalysisMismatch,
    /// The track's text needs `bytes` in `export.pdb`, where one row can
    /// take `max` at most (issue #293).
    RowTooLarge { bytes: usize, max: usize },
    /// The file is `bytes` long and the stick is FAT, which holds no file
    /// of 4 GiB or more (issue #432).
    TooLargeForFat { bytes: u64 },
}

/// One byte more than the largest file FAT32 can hold.
const FAT_FILE_LIMIT: u64 = 1 << 32;

/// Whether a file of `bytes` cannot be written to a stick with this
/// filesystem. An unknown filesystem rules nothing out.
fn too_large_for(filesystem: Option<&volume::FileSystem>, bytes: u64) -> bool {
    filesystem == Some(&volume::FileSystem::Fat) && bytes >= FAT_FILE_LIMIT
}

impl std::fmt::Display for SkipReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInCollection => f.write_str("not in the collection"),
            Self::SourceMissing(path) => write!(f, "source file missing: {}", path.display()),
            Self::NoAnalysis => f.write_str("no rekordbox analysis found (analyse it in rekordbox first, or pass --generate-analysis)"),
            Self::AnalysisMismatch => f.write_str("the rekordbox analysis found for this file name does not match the XML's beat grid (export the XML again after changing the grid, or pass --generate-analysis)"),
            Self::TooLargeForFat { bytes } => write!(f, "the file is {:.1} GiB and a FAT32 stick holds no file of 4 GiB or more; format the stick as exFAT or HFS+ if every player you use reads that, or export a shorter or smaller file", *bytes as f64 / (1u64 << 30) as f64),
            Self::RowTooLarge { bytes, max } => write!(f, "its title, comment and other text take {bytes} bytes in export.pdb, and a database page holds at most {max}; shorten the comment in rekordbox and export the XML again"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Skipped {
    pub name: String,
    pub reason: SkipReason,
    /// The source file is not there (a drive not mounted, a file moved). A
    /// copy from an earlier export may still be on the stick, so `--prune`
    /// leaves the stick alone in such a run (issue #291).
    pub source_missing: bool,
}

/// A track that failed while [`export`] ran and was left out of the database.
#[derive(Debug, Clone)]
pub struct Failure {
    /// The track's `Name` in the XML. Two tracks can share one.
    pub name: String,
    /// [`PlanTrack::source`], the path `Progress::on_file_done` gets.
    pub source: PathBuf,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct PlanTrack {
    pub device: DeviceTrack,
    pub source: PathBuf,
    /// rekordbox's own analysis to copy; `None` means generate it from the audio.
    pub anlz: Option<Entry>,
    /// The FLAC changed after rekordbox analysed it, so the seek table in
    /// that analysis points into the old file (issue #219). [`export`] checks
    /// again when it reads the analysis and rebuilds the table from the file.
    pub stale_seek_table: bool,
    /// The XML's file is not there (a drive not mounted, a NAS asleep), but
    /// the stick still holds the track from an earlier export, so `source`
    /// is that copy and the track stays as it is (issue #291).
    pub source_offline: bool,
}

/// What rekordbox 7 writes into `PIONEER/rekordbox/` beside `export.pdb`: the
/// OneLibrary database with its `-wal` and `-shm`, `exportExt.pdb`, the
/// Device Library's extension tables (My Tags), and since 7.3 the sync
/// baseline `exportSyncCore.db` with its `-wal` and `-shm`. Left next to a
/// new `export.pdb` they describe rekordbox's old library, which rekordbox
/// reports as "a library inconsistency on the device" and OneLibrary players
/// show instead of ours (issue #208). A stale baseline is worse: rekordbox
/// 7.3 then writes an empty OneLibrary without a word, where without one it
/// converts our `export.pdb` in full (issue #402). With
/// [`Options::onelibrary`] the database is replaced and the rest removed.
pub const ONELIBRARY_FILES: [&str; 7] = [
    "exportLibrary.db",
    "exportLibrary.db-wal",
    "exportLibrary.db-shm",
    EXT_FILE,
    "exportSyncCore.db",
    "exportSyncCore.db-wal",
    "exportSyncCore.db-shm",
];

/// The Device Library's My Tags, which [`Options::my_tags`] writes.
pub const EXT_FILE: &str = "exportExt.pdb";

#[derive(Debug)]
pub struct Plan {
    pub library: Library,
    pub tracks: Vec<PlanTrack>,
    /// Indices into `library.playlists`.
    pub selected: Vec<usize>,
    pub skipped: Vec<Skipped>,
    /// `None` with `no_settings`.
    pub settings_dir: Option<PathBuf>,
    /// Settings files to copy, already validated so a bad one fails before
    /// anything is written. Those in `settings_kept` are left out.
    pub settings_files: Vec<&'static str>,
    /// Settings files on the stick that a player saved there (issue #234).
    /// The export leaves them as they are instead of copying rekordbox's.
    pub settings_kept: Vec<settings::PlayerSaved>,
    /// The custom jog display image the copied `DEVSETTING.DAT` asks for
    /// (issue #439). A caller should warn on [`settings::CustomImage::Missing`].
    pub custom_image: settings::CustomImage,
    pub anlz_roots: Vec<PathBuf>,
    pub anlz_files_indexed: usize,
    pub device: PathBuf,
    /// `false` when the device is a directory on the disk of its parent, such
    /// as an empty mount point with no stick mounted on it.
    pub volume_root: bool,
    /// Filesystem of the stick; `None` where it cannot be read, and when the
    /// device is not a volume root.
    pub filesystem: Option<volume::FileSystem>,
    /// Partition table of the disk the stick's volume is on, best effort. A
    /// caller that cannot run `diskutil` or `lsblk` (a sandboxed app) can set
    /// it itself before showing [`Plan::format_warnings`].
    pub partition_table: Option<volume::PartitionTable>,
    /// MBR type id of the stick's partition, read on Linux only (issue
    /// #288): macOS does not mount FAT on another type at all.
    pub partition_type: Option<u8>,
    /// The folder the library goes into, see [`library_root`] (issue #287).
    pub root: Root,
    /// The stick is HFS+ and its library is under `PIONEER`, which a
    /// CDJ-3000 does not read there: [`export`] renames `PIONEER` to
    /// `.PIONEER` before it writes anything, and `root` is already
    /// [`Root::Hidden`]. Everything the plan read from the stick's library
    /// came from `PIONEER`.
    pub moves_library: bool,
    /// Those of [`ONELIBRARY_FILES`] on the stick, in that order. [`export`]
    /// removes them once it has written `export.pdb`, so a cancelled or
    /// failed run leaves both of the stick's libraries as they were.
    pub onelibrary_files: Vec<&'static str>,
    /// Play history a player recorded in the stick's `export.pdb` or
    /// `exportLibrary.db`. The export carries it into the new ones, less the
    /// plays of tracks it does not put on the stick
    /// ([`pdb::PlayerHistory::dropped`], issues #286 and #468).
    pub player_history: Option<pdb::PlayerHistory>,
    /// The stick's `exportLibrary.db` could not be read, so play history that
    /// is only there is lost when the export replaces or removes it.
    pub onelibrary_unreadable: bool,
    /// Colour names, browse columns, categories, sort list and background
    /// colour from the stick's `export.pdb`, which rekordbox writes from its
    /// preferences and the XML lacks; rekordbox's defaults on a stick without
    /// one (issue #289).
    pub preferences: pdb::Preferences,
    /// Parts of [`Plan::preferences`] the stick's `export.pdb` holds in a form
    /// baken does not read, left at rekordbox's defaults.
    pub preferences_unreadable: Vec<&'static str>,
    /// With [`Options::artwork`]: the artwork id each track on the stick has,
    /// by stick path. A track keeps its id, so its files stay as they are
    /// (issue #290).
    pub artwork_ids: HashMap<String, u32>,
    /// What the export writes to the stick, estimated from above (issue
    /// #233): audio and analysis files not already there, `export.pdb`, the
    /// settings files and new directories, in whole allocation units, less
    /// what it overwrites. [`plan`] fails with [`Error::NotEnoughSpace`] when
    /// this exceeds `space_available`.
    pub space_needed: u64,
    /// Free space on the stick's volume; `None` where it cannot be read
    /// (Windows, or `statvfs` failed), and then nothing is checked.
    pub space_available: Option<u64>,
    pub device_name: String,
    pub cdjsafe: bool,
    pub prune: bool,
    /// [`Options::onelibrary`].
    pub onelibrary: bool,
    /// [`Options::artwork`].
    pub artwork: bool,
    /// [`Options::my_tags`], read and checked.
    pub my_tags: Option<mytags::MyTags>,
    /// [`Options::browse`], read and checked; [`Plan::preferences`] already
    /// holds its lists.
    pub browse: Option<browse::Browse>,
}

impl Plan {
    /// Tracks whose analysis files will be generated rather than copied.
    pub fn generated(&self) -> usize {
        self.tracks.iter().filter(|t| t.anlz.is_none()).count()
    }

    /// Generated tracks whose XML carries no beat grid (`TEMPO`), so they get
    /// none on the stick either.
    pub fn without_grid(&self) -> usize {
        self.tracks
            .iter()
            .filter(|t| t.anlz.is_none() && t.device.track.tempos.is_empty())
            .count()
    }

    /// Tracks that get an active loop from a memory loop named `[active]` (issue #210).
    pub fn active_loops(&self) -> usize {
        self.tracks
            .iter()
            .filter(|t| collection::active_loop(&t.device.track.cues).is_some())
            .count()
    }

    /// Memory cues and loops that get a colour from their name, as in
    /// `[red] Drop` (issue #379).
    pub fn coloured_memory_cues(&self) -> usize {
        self.tracks
            .iter()
            .flat_map(|t| &t.device.track.cues)
            .filter(|c| !c.is_hot() && c.colour.is_some())
            .count()
    }

    /// Tracks whose FLAC changed after rekordbox analysed it (a headroom run
    /// re-encodes FLAC), so that its seek table is rebuilt from the file.
    pub fn stale_seek_tables(&self) -> impl Iterator<Item = &PlanTrack> {
        self.tracks.iter().filter(|t| t.stale_seek_table)
    }

    /// Tracks whose source is not there and that stay on the stick as an
    /// earlier export left them ([`PlanTrack::source_offline`]).
    pub fn offline(&self) -> impl Iterator<Item = &PlanTrack> {
        self.tracks.iter().filter(|t| t.source_offline)
    }

    /// Tracks whose `[active]` marks do not name exactly one memory loop.
    pub fn active_loop_warnings(&self) -> Vec<collection::ActiveLoopWarning> {
        self.tracks
            .iter()
            .filter_map(|t| collection::ActiveLoopWarning::check(&t.device.track))
            .collect()
    }

    /// What the stick's filesystem or partition table rules out (issues #184
    /// and #288).
    pub fn format_warnings(&self) -> Vec<volume::FormatWarning> {
        let mut out = volume::warnings(self.filesystem.as_ref(), self.partition_table);
        out.extend(volume::partition_type_warning(
            self.filesystem.as_ref(),
            self.partition_table,
            self.partition_type,
        ));
        out
    }

    pub fn playlist_names(&self) -> Vec<&str> {
        self.selected
            .iter()
            .map(|&i| self.library.playlists[i].path.as_str())
            .collect()
    }
}

#[derive(Debug, Default)]
pub struct Report {
    /// Audio files written from the source, also over a stick file that no
    /// longer matched it.
    pub copied: usize,
    /// Audio files already on the stick that still match their source.
    pub kept: usize,
    pub transcoded: usize,
    pub anlz_files: usize,
    /// Analysis files already on the stick byte for byte, so not written again.
    pub anlz_unchanged: usize,
    /// Tracks whose analysis files were generated from the audio.
    pub anlz_generated: usize,
    pub pruned: usize,
    /// AppleDouble `._` files left on the stick because the system refused to
    /// remove them: inside the App Sandbox the `._X` of a file the app wrote
    /// cannot be unlinked while `X` exists (issue #192).
    pub apple_double_kept: usize,
    /// [`ONELIBRARY_FILES`] removed after `export.pdb` was written (issue #208).
    pub onelibrary_removed: usize,
    /// [`ONELIBRARY_FILES`] the system did not let the export remove, so they
    /// are still on the stick next to the new `export.pdb`. Counted rather
    /// than failing the run, which has written `export.pdb` by then.
    pub onelibrary_kept: usize,
    /// [`Options::onelibrary`]: `exportLibrary.db` was written.
    pub onelibrary_written: bool,
    /// Why it was not, though asked for. The run goes on as without the
    /// option, so the stick has no OneLibrary rather than the old one.
    pub onelibrary_error: Option<String>,
    /// [`Options::my_tags`]: [`EXT_FILE`] was written.
    pub my_tags_written: bool,
    /// [`Plan::custom_image`] was copied into the stick's root.
    pub custom_image_written: bool,
    /// Why it was not, though asked for. An old one is removed, as without
    /// the option.
    pub my_tags_error: Option<String>,
    /// [`Options::artwork`]: tracks that got artwork.
    pub artwork: usize,
    /// Artwork files not written again: already on the stick byte for byte,
    /// or left as they are beside audio that did not change (issue #367).
    pub artwork_unchanged: usize,
    /// FLAC seek tables rebuilt because the file changed after rekordbox
    /// analysed it (issue #219).
    pub seek_tables_rebuilt: usize,
    /// Such tables that could not be rebuilt, because the file's frames could
    /// not all be found, and were left out.
    pub seek_tables_dropped: usize,
    /// Tracks whose audio has packets that do not decode, by name: found
    /// while transcoding or generating the analysis, which are silent there
    /// (issue #467). A plain copy with rekordbox's analysis is not decoded.
    pub damaged: Vec<(String, DecodeErrors)>,
    pub cancelled: bool,
    pub failures: Vec<Failure>,
    /// What could not be done after `export.pdb` was written: copying My
    /// Settings, removing a stale file, removing a `._` file. The stick has
    /// its new library by then, so these are listed here and not returned as
    /// an error, which would lose this report (issue #322).
    pub unfinished: Vec<String>,
    /// `prune` was asked for and not done because tracks failed or their
    /// sources were missing: their files from an earlier export are not in
    /// `export.pdb` this time and would otherwise go (a stick that filled up,
    /// a NAS that was asleep or not mounted).
    pub prune_skipped: bool,
    /// Tracks the plan skipped because their source file was missing
    /// ([`Skipped::source_missing`]).
    pub sources_missing: usize,
    /// Plays of [`Plan::player_history`] carried into the new libraries.
    pub history_plays: usize,
    /// Plays left out because their track is not on the stick this time.
    pub history_dropped: usize,
    pub tracks_in_database: usize,
}

pub fn plan(opts: &Options) -> Result<Plan> {
    if !opts.device.is_dir() {
        return Err(Error::DeviceNotFound(opts.device.clone()));
    }
    let volume_root = is_volume_root(&opts.device);
    let (filesystem, partition_table, partition_type) = if volume_root {
        let (fs, table) = volume::probe(&opts.device);
        (fs, table, volume::partition_type(&opts.device))
    } else {
        (None, None, None)
    };
    let (root, moves_library) = library_root(&opts.device, filesystem.as_ref())?;
    // where the stick's library is now, which `export` may still move
    let library_dir = opts.device.join(if moves_library {
        Root::Pioneer.name()
    } else {
        root.name()
    });
    let (settings_dir, settings_files, settings_kept, custom_image) = if opts.no_settings {
        (None, Vec::new(), Vec::new(), settings::CustomImage::Off)
    } else {
        let dir = settings::locate(opts.settings_dir.as_deref())
            .map_err(|searched| Error::SettingsNotFound { searched })?;
        let mut files = settings::files(&dir)?;
        let kept = settings::player_saved(&library_dir, &files);
        files.retain(|f| kept.iter().all(|k| k.file != *f));
        let image = settings::custom_image(&dir, &files);
        (Some(dir), files, kept, image)
    };

    let library = Library::load(&opts.xml)?;
    let selected = select_playlists(&library, &opts.playlists)?;
    let my_tags = opts
        .my_tags
        .as_deref()
        .map(mytags::MyTags::load)
        .transpose()?;
    let browse = opts
        .browse
        .as_deref()
        .map(browse::Browse::load)
        .transpose()?;

    let anlz_roots = if opts.anlz_roots.is_empty() {
        anlz::locate::default_roots()
    } else {
        opts.anlz_roots.clone()
    };
    if anlz_roots.is_empty() && !opts.generate_analysis {
        return Err(Error::NoAnlzRoot {
            searched: anlz_roots,
        });
    }
    let index = AnlzIndex::build(&anlz_roots)?;

    let mut seen = HashSet::new();
    let mut skipped = Vec::new();
    let mut tracks = Vec::new();
    let mut layout = layout::Layout::default();
    let mut anlz_slots = AnlzSlots::under(root);
    for &pi in &selected {
        for &tid in &library.playlists[pi].track_ids {
            if !seen.insert(tid) {
                continue;
            }
            let Some(track) = library.track(tid) else {
                skipped.push(Skipped {
                    name: format!("TrackID {tid}"),
                    reason: SkipReason::NotInCollection,
                    source_missing: false,
                });
                continue;
            };
            // `--cdjsafe` puts an MP3 on the stick, named after the source
            let on_stick = if opts.cdjsafe {
                let mp3 = Path::new(&track.location).with_extension("mp3");
                collection::Track {
                    location: mp3.to_string_lossy().into_owned(),
                    ..track.clone()
                }
            } else {
                track.clone()
            };
            let mut source = PathBuf::from(&track.location);
            let mut source_offline = false;
            let meta = match std::fs::metadata(&source) {
                Ok(meta) => meta,
                Err(_) => {
                    let copy = device_path(&opts.device, &layout.peek(&on_stick));
                    match offline_copy(&copy, track, opts.cdjsafe) {
                        Some(meta) => {
                            source_offline = true;
                            source = copy;
                            meta
                        }
                        None => {
                            skipped.push(Skipped {
                                name: track.name.clone(),
                                reason: SkipReason::SourceMissing(source),
                                source_missing: true,
                            });
                            continue;
                        }
                    }
                }
            };
            // `--cdjsafe` writes a 320 kbps MP3, which stays far below the limit
            if !opts.cdjsafe && too_large_for(filesystem.as_ref(), meta.len()) {
                skipped.push(Skipped {
                    name: track.name.clone(),
                    reason: SkipReason::TooLargeForFat { bytes: meta.len() },
                    source_missing: false,
                });
                continue;
            }
            let entry = index.find(track);
            if entry.is_none() && !opts.generate_analysis {
                let reason = if index.has_name(track) {
                    SkipReason::AnalysisMismatch
                } else {
                    SkipReason::NoAnalysis
                };
                skipped.push(Skipped {
                    name: track.name.clone(),
                    reason,
                    source_missing: false,
                });
                continue;
            }
            let usb_path = layout.assign(&on_stick);
            let (file_type, bitrate, sample_rate, sample_depth) = if opts.cdjsafe {
                (pdb::rows::FILE_TYPE_MP3, 320, 44100, 16)
            } else {
                (
                    build::file_type_for(&track.kind, track.file_name()),
                    track.bit_rate,
                    track.sample_rate,
                    layout::sample_depth(&source),
                )
            };
            let (anlz_dir, anlz_index) = anlz_slots.assign(&usb_path);
            tracks.push(PlanTrack {
                device: DeviceTrack {
                    anlz_dir,
                    anlz_index,
                    usb_path,
                    track: track.clone(),
                    file_size: meta.len(),
                    sample_depth,
                    file_type,
                    bitrate,
                    sample_rate,
                    artwork_id: 0,
                },
                source,
                anlz: entry.cloned(),
                stale_seek_table: false,
                source_offline,
            });
        }
    }
    if tracks.is_empty() {
        return Err(Error::NothingToExport);
    }
    // `--cdjsafe` writes MP3s, which carry no seek table of this kind.
    if !opts.cdjsafe {
        tracks
            .par_iter_mut()
            .for_each(|t| t.stale_seek_table = has_stale_seek_table(t));
    }
    let device_name = opts
        .device_name
        .clone()
        .or_else(|| {
            opts.device
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "USB".into());
    let rb_dir = library_dir.join("rekordbox");
    let onelibrary_files: Vec<&str> = ONELIBRARY_FILES
        .into_iter()
        .filter(|f| rb_dir.join(f).symlink_metadata().is_ok())
        .collect();
    let on_stick = std::fs::read(rb_dir.join("export.pdb")).ok();
    let mut player_history = on_stick.as_deref().and_then(pdb::PlayerHistory::read);
    let mut onelibrary_unreadable = false;
    if onelibrary_files.contains(&onelibrary::FILE) {
        match onelibrary_history(&rb_dir) {
            Ok(Some(more)) => match &mut player_history {
                Some(history) => history.merge(more),
                None => player_history = Some(more),
            },
            Ok(None) => {}
            Err(_) => onelibrary_unreadable = true,
        }
    }
    let (mut preferences, mut preferences_unreadable) = on_stick
        .as_deref()
        .and_then(pdb::read::preferences)
        .unwrap_or_default();
    if let Some(browse) = &browse {
        browse.apply(&mut preferences);
        preferences_unreadable.retain(|what| !browse.replaces().contains(what));
    }
    let artwork_ids = match &on_stick {
        Some(pdb) if opts.artwork => pdb::read::artwork_ids(pdb),
        _ => HashMap::new(),
    };
    // An export with artwork leaves without an id only the tracks that have
    // no picture; one without artwork says nothing about them.
    let without_picture = match &on_stick {
        Some(pdb) if !artwork_ids.is_empty() => {
            let mut paths = pdb::read::track_paths(pdb);
            paths.retain(|p| !artwork_ids.contains_key(p));
            paths
        }
        _ => HashSet::new(),
    };

    let space = volume::space(&opts.device);
    let build = |tracks: &[PlanTrack]| {
        let devices: Vec<DeviceTrack> = tracks.iter().map(|t| t.device.clone()).collect();
        let model = build::build(
            &library,
            &devices,
            &selected,
            &device_name,
            &build::today(),
            root,
        );
        (devices, model)
    };
    let (mut devices, mut model) = build(&tracks);
    // A track whose text alone fills a database page cannot go into
    // export.pdb at all (issue #293). Rows follow the tracks one to one.
    let oversized: Vec<(usize, usize)> = model
        .tracks
        .iter()
        .map(|row| row.encode(0).len())
        .enumerate()
        .filter(|&(_, len)| len > pdb::page::MAX_ROW)
        .collect();
    if !oversized.is_empty() {
        for &(i, len) in oversized.iter().rev() {
            let t = tracks.remove(i);
            skipped.push(Skipped {
                name: t.device.track.name,
                reason: SkipReason::RowTooLarge {
                    bytes: len,
                    max: pdb::page::MAX_ROW,
                },
                source_missing: false,
            });
        }
        if tracks.is_empty() {
            return Err(Error::NothingToExport);
        }
        (devices, model) = build(&tracks);
    }
    if let Some(tags) = &my_tags {
        tags.apply(&mut model, &devices);
    }
    model.preferences = preferences.clone();
    if let Some(history) = &mut player_history {
        history.dropped = history.carry_into(&mut model);
    }
    let mut library_lens = vec![pdb::write(&model).map_err(too_large)?.len() as u64];
    if my_tags.is_some() {
        library_lens.push(pdb::write_ext(&model).map_err(too_large)?.len() as u64);
    }
    if opts.onelibrary {
        library_lens.push(onelibrary::estimated_len(&model));
    }
    if let Some(dir) = &settings_dir {
        library_lens.extend(
            settings_files
                .iter()
                .map(|f| dir.join(f).metadata().map_or(0, |m| m.len())),
        );
    }
    if let settings::CustomImage::Copy(image) = &custom_image {
        library_lens.push(image.metadata().map_or(0, |m| m.len()));
    }
    // macOS puts xattrs on every file a process under a third-party app
    // writes, which FAT and exFAT keep in a `._` file (issue #196)
    let sidecars = cfg!(target_os = "macos")
        && matches!(
            filesystem,
            Some(volume::FileSystem::Fat | volume::FileSystem::ExFat)
        );
    let mut tally = Tally::new(&opts.device, space.map_or(1, |s| s.unit), sidecars);
    if moves_library {
        tally.moved = Some((opts.device.join(root.name()), library_dir.clone()));
    }
    let space_needed = space_needed(
        tally,
        opts,
        root,
        &tracks,
        &library_lens,
        &artwork_ids,
        &without_picture,
    );
    if let Some(space) = space.filter(|s| s.available < space_needed) {
        return Err(Error::NotEnoughSpace {
            needed: space_needed,
            available: space.available,
        });
    }
    Ok(Plan {
        library,
        tracks,
        selected,
        skipped,
        settings_dir,
        settings_files,
        settings_kept,
        custom_image,
        anlz_roots,
        anlz_files_indexed: index.files,
        device: opts.device.clone(),
        volume_root,
        filesystem,
        partition_table,
        partition_type,
        root,
        moves_library,
        onelibrary_files,
        player_history,
        onelibrary_unreadable,
        preferences,
        preferences_unreadable,
        artwork_ids,
        space_needed,
        space_available: space.map(|s| s.available),
        device_name,
        cdjsafe: opts.cdjsafe,
        prune: opts.prune,
        onelibrary: opts.onelibrary,
        artwork: opts.artwork,
        my_tags,
        browse,
    })
}

/// The play history in the `exportLibrary.db` in `rb_dir`.
fn onelibrary_history(rb_dir: &Path) -> anyhow::Result<Option<pdb::PlayerHistory>> {
    let db = std::fs::read(rb_dir.join(onelibrary::FILE))?;
    let wal = match std::fs::read(rb_dir.join(format!("{}-wal", onelibrary::FILE))) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        wal => wal?,
    };
    onelibrary::history(&db, &wal)
}

/// The library folder for this stick (issue #287), and whether `export`
/// moves the stick's library there first. On HFS+ that is always `.PIONEER`,
/// as rekordbox writes it there: a CDJ-3000 (fw 3.22) does not find a
/// library under `PIONEER` on HFS+, so one an earlier baken wrote there is
/// moved, unless a `.PIONEER` folder is already in the way
/// ([`Error::HiddenFolderInTheWay`]). Elsewhere it is the folder that
/// already holds a library (`rekordbox/export.pdb` or
/// `rekordbox/exportLibrary.db`), and `PIONEER` on a stick with none.
/// Libraries under both are [`Error::TwoLibraries`]: the export would
/// update only one of them.
fn library_root(device: &Path, fs: Option<&volume::FileSystem>) -> Result<(Root, bool)> {
    let has_library = |root: Root| {
        ["rekordbox/export.pdb", "rekordbox/exportLibrary.db"]
            .iter()
            .any(|f| device.join(root.name()).join(f).symlink_metadata().is_ok())
    };
    let hfs = matches!(
        fs,
        Some(volume::FileSystem::HfsPlus | volume::FileSystem::HfsPlusCaseSensitive)
    );
    match Root::ALL.map(has_library) {
        [true, true] => Err(Error::TwoLibraries(device.to_path_buf())),
        [true, false] if hfs => {
            // rename(2) replaces an empty directory, nothing else
            let hidden = device.join(Root::Hidden.name());
            let in_the_way = hidden.symlink_metadata().is_ok()
                && std::fs::read_dir(&hidden).map_or(true, |mut d| d.next().is_some());
            if in_the_way {
                Err(Error::HiddenFolderInTheWay(device.to_path_buf()))
            } else {
                Ok((Root::Hidden, true))
            }
        }
        [true, false] => Ok((Root::Pioneer, false)),
        [false, true] => Ok((Root::Hidden, false)),
        [false, false] if hfs => Ok((Root::Hidden, false)),
        [false, false] => Ok((Root::Pioneer, false)),
    }
}

/// The copy an earlier export left at `path` of a track whose source is not
/// there, if it can stand in for the source: the XML's `Size` exactly, or
/// with `--cdjsafe` a whole 320 kbps CBR MP3 at 44.1 kHz. Nothing here can
/// tell whether the source changed since that copy was made.
fn offline_copy(
    path: &Path,
    track: &collection::Track,
    cdjsafe: bool,
) -> Option<std::fs::Metadata> {
    let meta = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
    let fits = if cdjsafe {
        rewrite::mp3_audio(path)
            .is_ok_and(|mp3| mp3.complete && mp3.sample_rate == 44100 && mp3.kbps() == Some(320))
    } else {
        track.size > 0 && meta.len() == track.size
    };
    fits.then_some(meta)
}

/// A row of another table than the tracks' too large for a page: a name of
/// kilobytes in the XML, which [`plan`] does not try to pin on one track.
fn too_large(e: pdb::RowTooLarge) -> Error {
    Error::Other(anyhow::anyhow!(
        "export.pdb cannot hold a name from the XML: {e}"
    ))
}

/// Room for what the system puts on the stick beyond the files counted:
/// directories growing past their first allocation unit, filesystem metadata.
const SPACE_MARGIN: u64 = 1 << 20;

/// Most that is set aside for analysis and artwork files written again beside
/// audio that stays: 512 `._` files on 32 KiB clusters.
const REWRITE_ALLOWANCE: u64 = 16 << 20;

/// Tags and artwork a `--cdjsafe` MP3 carries over from its source.
const CDJSAFE_TAGS: u64 = 1 << 20;

/// Upper bounds of an 80 and a 240 pixel thumbnail at quality 85, which come
/// to about 3 and 20 KB for a cover.
const ARTWORK_SMALL: u64 = 16 << 10;
const ARTWORK_MEDIUM: u64 = 64 << 10;

/// What the run adds to the stick, counted from above, so that a stick that
/// passes does not fill up halfway (issue #233):
///
/// - the audio of every track not on the stick at the source's size (a
///   file of that size written again needs no more room), or for
///   `--cdjsafe` 320 kbps over the length plus [`CDJSAFE_TAGS`] unless the
///   transcode on the stick is recent enough to stay
///   ([`newer_than_source`]);
/// - the analysis files, see [`anlz_len`];
/// - `export.pdb` and, with `--my-tags`, `exportExt.pdb` as built from the
///   plan, `exportLibrary.db` as [`onelibrary::estimated_len`] puts it, the
///   settings files, and the directories the run creates;
/// - with `--artwork`, four thumbnails for every track under the id it
///   would get (whether its audio carries a picture is only known once it
///   is read), at most [`ARTWORK_SMALL`] and [`ARTWORK_MEDIUM`] bytes, but
///   none for a track whose audio stays and that the last export with
///   artwork found `without_picture`;
/// - with `sidecars`, the 4 KiB `._` file macOS writes beside every file and
///   directory the run writes on FAT and exFAT, until [`export`] removes it
///   ([`remove_track_sidecars`]);
/// - and [`SPACE_MARGIN`].
///
/// Analysis and artwork files already beside audio that stays are mostly not
/// written again, which only making them would tell. What all of them could
/// add counts up to [`REWRITE_ALLOWANCE`]: in full it grew with the library
/// and refused a nearly full stick (issue #465). A run that needs more stops
/// with the old `export.pdb` in place.
///
/// Every file takes whole allocation units of `unit` bytes. A file at the
/// same path counts against what replaces it, since writing over it frees it
/// first; the old `export.pdb` and settings files do not, since they stay
/// until the new ones are in place. Pruning frees space only after the
/// writes, so it counts for nothing.
fn space_needed(
    mut tally: Tally,
    opts: &Options,
    root: Root,
    tracks: &[PlanTrack],
    library_lens: &[u64],
    artwork_ids: &HashMap<String, u32>,
    without_picture: &HashSet<String>,
) -> u64 {
    let mut audio_stays = Vec::with_capacity(tracks.len());
    for pt in tracks {
        let dt = &pt.device;
        let audio = device_path(&opts.device, &dt.usb_path);
        let on_stick = tally.existing(&audio);
        let len = if opts.cdjsafe {
            let kept =
                on_stick.is_some() && (pt.source_offline || newer_than_source(&audio, &pt.source));
            (!kept).then(|| 40_000 * length_secs(dt) + CDJSAFE_TAGS)
        } else {
            (on_stick != Some(dt.file_size)).then_some(dt.file_size)
        };
        if let Some(len) = len {
            tally.file(len, on_stick);
        }
        let stays = len.is_none();
        audio_stays.push(stays);
        for kind in FileKind::ALL {
            let Some(len) = anlz_len(pt, kind) else {
                continue;
            };
            let path = device_path(&opts.device, &dt.anlz_path(kind.extension()));
            tally.beside_audio(&path, len, stays);
        }
    }
    if opts.artwork {
        // the ids `export` hands out, as if every track had a picture
        let mut ids = ArtworkIds::new(artwork_ids);
        for (pt, stays) in tracks.iter().zip(audio_stays) {
            if stays && without_picture.contains(&pt.device.usb_path) {
                continue;
            }
            for (path, medium) in artwork::files(root, ids.assign(&pt.device.usb_path)) {
                let len = if medium {
                    ARTWORK_MEDIUM
                } else {
                    ARTWORK_SMALL
                };
                tally.beside_audio(&device_path(&opts.device, &path), len, stays);
            }
        }
    }
    tally.dir(&opts.device.join(root.name()).join("rekordbox"));
    for &len in library_lens {
        tally.file(len, None);
    }
    tally.total()
}

/// Adds up [`space_needed`] in whole allocation units.
struct Tally<'a> {
    device: &'a Path,
    unit: u64,
    /// What a `._` file takes, or 0.
    sidecar: u64,
    needed: u64,
    freed: u64,
    /// What writing again every file beside audio that stays would add.
    rewrites: u64,
    /// Directories looked at, and whether each was on the stick.
    dirs: HashMap<PathBuf, bool>,
    /// The library folder the export writes and the one it renames to it
    /// first ([`Plan::moves_library`]): paths under the first are looked
    /// up under the second.
    moved: Option<(PathBuf, PathBuf)>,
}

impl<'a> Tally<'a> {
    fn new(device: &'a Path, unit: u64, sidecars: bool) -> Self {
        let mut tally = Tally {
            device,
            unit: unit.max(1),
            sidecar: 0,
            needed: SPACE_MARGIN,
            freed: 0,
            rewrites: 0,
            dirs: HashMap::new(),
            moved: None,
        };
        if sidecars {
            tally.sidecar = tally.units(4096);
        }
        tally
    }

    fn units(&self, len: u64) -> u64 {
        len.div_ceil(self.unit) * self.unit
    }

    /// A file of `len` bytes written over one of `old` bytes, if any.
    fn file(&mut self, len: u64, old: Option<u64>) {
        self.needed += self.units(len) + self.sidecar;
        self.freed += old.map_or(0, |old| self.units(old));
    }

    /// An analysis or artwork file of at most `len` bytes at `path`. One
    /// already there is probably not written again if the audio `stays`.
    fn beside_audio(&mut self, path: &Path, len: u64, stays: bool) {
        match self.existing(path) {
            Some(old) if stays => {
                self.rewrites += self.units(len).saturating_sub(self.units(old)) + self.sidecar;
            }
            old => self.file(len, old),
        }
    }

    /// Whether `dir` is on the stick. One that is not counts once, as do
    /// the parents it lacks.
    fn dir(&mut self, dir: &Path) -> bool {
        if let Some(&there) = self.dirs.get(dir) {
            return there;
        }
        let there = dir == self.device || self.now(dir).is_dir();
        if !there {
            self.needed += self.unit + self.sidecar;
            if let Some(parent) = dir.parent() {
                self.dir(parent);
            }
        }
        self.dirs.insert(dir.to_path_buf(), there);
        there
    }

    /// The size of the file at `path`, counting the directories it needs.
    fn existing(&mut self, path: &Path) -> Option<u64> {
        let dir = path.parent()?;
        if !self.dir(dir) {
            return None;
        }
        std::fs::metadata(self.now(path))
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len())
    }

    /// Where `path` is on the stick before the export starts.
    fn now(&self, path: &Path) -> PathBuf {
        match &self.moved {
            Some((to, from)) => match path.strip_prefix(to) {
                Ok(rest) => from.join(rest),
                Err(_) => path.to_path_buf(),
            },
            None => path.to_path_buf(),
        }
    }

    fn total(&self) -> u64 {
        self.needed.saturating_sub(self.freed) + self.rewrites.min(REWRITE_ALLOWANCE)
    }
}

/// The track's length in whole seconds, from above: `TotalTime` is
/// truncated, and without it the file's size is read as 128 kbps.
fn length_secs(dt: &DeviceTrack) -> u64 {
    match dt.track.total_time {
        0 => dt.file_size / 16_000 + 1,
        secs => u64::from(secs) + 1,
    }
}

/// An analysis file of `pt` as it goes on the stick, from above. Copied,
/// rekordbox's own file plus what the stick path in `PPTH` (instead of
/// `?/<name>`) and the cue lists, empty in the local file, add: a cue is a
/// 56-byte `PCPT` and, as a hot cue, an 88-byte `PCP2` with its name in
/// UTF-16. Generated, the sizes [`generate::build_files`] writes: the column
/// waveforms take 150 bytes per second in `PWV3`, 300 in `PWV5` and 450 in
/// `PWV7`, a beat 8 bytes in `PQTZ` (40 a second covers 300 BPM), the rest is
/// fixed (68.7 KB in all for a 60 s track). `None` for a `.2EX` rekordbox
/// did not write.
fn anlz_len(pt: &PlanTrack, kind: FileKind) -> Option<u64> {
    let dt = &pt.device;
    let cues: usize = dt
        .track
        .cues
        .iter()
        .map(|c| 56 + 88 + 2 * (c.name.len() + 1))
        .sum();
    let added = (2 * (dt.usb_path.len() + 1) + cues + 256) as u64;
    match &pt.anlz {
        Some(entry) => std::fs::metadata(entry.sibling(kind.extension()))
            .ok()
            .map(|m| m.len() + added),
        None => {
            let (fixed, per_second) = match kind {
                FileKind::Dat => (4 << 10, 40),
                FileKind::Ext => (8 << 10, 450),
                FileKind::TwoEx => (4 << 10, 450),
            };
            Some(fixed + per_second * length_secs(dt) + added)
        }
    }
}

/// Whether the FLAC seek table in `pt`'s rekordbox analysis no longer fits
/// its file. What cannot be read counts as fitting, so the table is then
/// copied as it always was.
fn has_stale_seek_table(pt: &PlanTrack) -> bool {
    let Some(entry) = pt.anlz.as_ref() else {
        return false;
    };
    if pt.device.file_type != pdb::rows::FILE_TYPE_FLAC {
        return false;
    }
    let Ok(Some(ext)) = read_optional(&entry.sibling(FileKind::Ext.extension())) else {
        return false;
    };
    ext.find(flac::TAG)
        .is_some_and(|table| flac::is_stale(table, &pt.source).unwrap_or(false))
}

fn select_playlists(library: &Library, names: &[String]) -> Result<Vec<usize>> {
    let mut out = Vec::new();
    if names.is_empty() {
        for (i, p) in library.playlists.iter().enumerate() {
            if !p.is_folder && p.key_type == "0" {
                out.push(i);
            }
        }
    } else {
        for name in names {
            let name = name.trim().trim_matches('/');
            let (i, p) = library
                .playlists
                .iter()
                .enumerate()
                .find(|(_, p)| p.path == name && !p.is_folder)
                .ok_or_else(|| Error::PlaylistNotFound(name.to_string()))?;
            if p.key_type != "0" {
                return Err(Error::UnsupportedPlaylistType {
                    path: p.path.clone(),
                    key_type: p.key_type.clone(),
                });
            }
            if !out.contains(&i) {
                out.push(i);
            }
        }
    }
    if out.is_empty() {
        return Err(Error::NoPlaylists);
    }
    Ok(out)
}

#[cfg(unix)]
fn is_volume_root(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(dir) = std::fs::canonicalize(dir) else {
        return true;
    };
    let Some(parent) = dir.parent() else {
        return true;
    };
    match (std::fs::metadata(&dir), std::fs::metadata(parent)) {
        (Ok(d), Ok(p)) => d.dev() != p.dev(),
        _ => true,
    }
}

/// Not checked on Windows, where a stick is a drive letter rather than a mount point.
#[cfg(not(unix))]
fn is_volume_root(_: &Path) -> bool {
    true
}

fn device_path(device: &Path, usb_path: &str) -> PathBuf {
    device.join(usb_path.trim_start_matches('/'))
}

/// Device and inode number of the device directory. A stick unmounted
/// during the run leaves nothing there, or the empty mount point on the
/// parent's disk, which would take every later write without an error.
#[cfg(unix)]
fn device_identity(dir: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(dir).ok().map(|m| (m.dev(), m.ino()))
}

/// A drive letter only tells whether it is still there.
#[cfg(not(unix))]
fn device_identity(dir: &Path) -> Option<(u64, u64)> {
    dir.is_dir().then_some((0, 0))
}

/// Whether the device directory is still the one the run started on. A
/// FAT root has no inode on disk and macOS 15.1 hands out a new number
/// after every write, so a mount root is known by its device alone; a
/// folder below one also needs its inode.
fn same_device(root: bool, before: Option<(u64, u64)>, now: Option<(u64, u64)>) -> bool {
    match (before, now) {
        (Some(b), Some(n)) => b.0 == n.0 && (root || b.1 == n.1),
        (b, n) => b == n,
    }
}

/// An error from the stick rather than from a source file, so that
/// [`export`] can tell a stick that failed as a whole from a track that did.
#[derive(Debug)]
struct StickError {
    path: PathBuf,
    err: std::io::Error,
}

impl StickError {
    fn at(path: &Path) -> impl FnOnce(std::io::Error) -> anyhow::Error + '_ {
        move |err| {
            StickError {
                path: path.to_path_buf(),
                err,
            }
            .into()
        }
    }

    /// The stick is full, read-only or not answering (EIO, ENXIO, ENODEV:
    /// 5, 6 and 19 on Linux and macOS alike), so every track after this one
    /// would fail the same way.
    fn ends_the_run(&self) -> bool {
        use std::io::ErrorKind::*;
        matches!(self.err.kind(), StorageFull | ReadOnlyFilesystem)
            || cfg!(unix) && matches!(self.err.raw_os_error(), Some(5 | 6 | 19))
    }
}

/// The OS message only: a failure is listed under the track's name already.
impl std::fmt::Display for StickError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.err.fmt(f)
    }
}

impl std::error::Error for StickError {}

/// Write `plan` to the stick. A cancel returns the report with `cancelled`
/// set; a stick that fails as a whole (full, read-only, gone) stops the run
/// with [`Error::DeviceWrite`], since every later track would fail the same
/// way. Either way `export.pdb` stays as it was, and so the files written
/// so far are in no library until a later run takes them up.
pub fn export(plan: &Plan, progress: &dyn Progress, cancel: &CancelToken) -> Result<Report> {
    let mut report = Report::default();
    let total = plan.tracks.len();
    let mut exported: Vec<DeviceTrack> = Vec::with_capacity(total);
    let mut wanted: HashSet<PathBuf> = HashSet::new();

    let library_dir = plan.device.join(plan.root.name());
    // An HFS+ stick an earlier baken wrote under `PIONEER`: the files stay
    // and only the folder's name changes, so a re-export finds them all.
    if plan.moves_library {
        let from = plan.device.join(Root::Pioneer.name());
        std::fs::rename(&from, &library_dir)
            .map_err(|err| Error::DeviceWrite { path: from, err })?;
    }
    // Before the first track, so a stick that is not mounted, read-only or gone
    // stops the run with a reason instead of failing every track (issue #165).
    let rb_dir = library_dir.join("rekordbox");
    let probe = rb_dir.join(".baken-write-test");
    std::fs::create_dir_all(&rb_dir)
        .and_then(|()| std::fs::write(&probe, b""))
        .and_then(|()| std::fs::remove_file(&probe))
        .map_err(|err| Error::DeviceWrite {
            path: rb_dir.clone(),
            err,
        })?;
    // The stick may have filled up since the plan, which a front-end shows
    // before the run starts.
    if let Some(space) = volume::space(&plan.device)
        .filter(|s| plan.space_available.is_some() && s.available < plan.space_needed)
    {
        return Err(Error::NotEnoughSpace {
            needed: plan.space_needed,
            available: space.available,
        });
    }
    let identity = device_identity(&plan.device);
    let root = is_volume_root(&plan.device);
    let still_mounted = || {
        let now = device_identity(&plan.device);
        if same_device(root, identity, now) {
            return Ok(());
        }
        let name = |id: Option<(u64, u64)>| match id {
            Some((dev, ino)) => format!("device {dev} inode {ino}"),
            None => "nothing".to_string(),
        };
        Err(Error::DeviceWrite {
            path: plan.device.clone(),
            err: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "the stick is no longer mounted there ({} at the start, {} now)",
                    name(identity),
                    name(now)
                ),
            ),
        })
    };

    // Set when the stick fails as a whole: the run stops at that track,
    // the workers stop preparing, and `export.pdb` stays as it was.
    let mut stopped = None;
    let mut artwork_ids = ArtworkIds::new(&plan.artwork_ids);
    let ahead = Ahead::new(total);
    let (tx, rx) = mpsc::channel::<(usize, anyhow::Result<Prepared>)>();
    std::thread::scope(|s| {
        for _ in 0..ahead.workers {
            let tx = tx.clone();
            let ahead = &ahead;
            s.spawn(move || {
                while let Some(i) = ahead.take() {
                    // a panic (a decoder on a broken file) fails that track
                    // instead of leaving the writer waiting for it forever
                    let prepared = std::panic::catch_unwind(AssertUnwindSafe(|| {
                        prepare(plan, &plan.tracks[i])
                    }))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("preparing the track panicked")));
                    if tx.send((i, prepared)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        let _stop = StopOnDrop(&ahead);
        let mut ready = BTreeMap::new();
        for (i, pt) in plan.tracks.iter().enumerate() {
            if cancel.is_cancelled() {
                report.cancelled = true;
                break;
            }
            let prepared = loop {
                if let Some(p) = ready.remove(&i) {
                    break p;
                }
                let (j, p) = rx.recv().expect("every track is prepared once");
                ready.insert(j, p);
            };
            if let Err(e) = still_mounted() {
                stopped = Some(e);
                break;
            }
            let damage = prepared.as_ref().ok().and_then(|p| p.errors);
            match prepared.and_then(|p| write_track(plan, pt, p, &mut artwork_ids, &mut report)) {
                Ok(dt) => {
                    wanted.insert(device_path(&plan.device, &dt.usb_path));
                    for kind in FileKind::ALL {
                        wanted.insert(device_path(&plan.device, &dt.anlz_path(kind.extension())));
                    }
                    if dt.artwork_id != 0 {
                        for (path, _) in artwork::files(plan.root, dt.artwork_id) {
                            wanted.insert(device_path(&plan.device, &path));
                        }
                    }
                    let name = || pt.device.track.name.clone();
                    report.damaged.extend(damage.map(|e| (name(), e)));
                    exported.push(dt);
                }
                Err(e) => {
                    let message = match e.downcast::<StickError>() {
                        Ok(e) if e.ends_the_run() => {
                            stopped = Some(Error::DeviceWrite {
                                path: e.path,
                                err: e.err,
                            });
                            break;
                        }
                        Ok(e) => e.to_string(),
                        Err(e) => e.to_string(),
                    };
                    report.failures.push(Failure {
                        name: pt.device.track.name.clone(),
                        source: pt.source.clone(),
                        message,
                    });
                }
            }
            progress.on_file_done(i + 1, total, &pt.source);
            ahead.written(i + 1);
        }
    });
    if report.cancelled {
        return Ok(report);
    }
    if let Some(e) = stopped {
        // The `._` files of this run would take the room the next one needs.
        if matches!(&e, Error::DeviceWrite { err, .. } if err.kind() == std::io::ErrorKind::StorageFull)
        {
            remove_track_sidecars(plan, &mut report);
        }
        return Err(e);
    }
    // Sources that went away after the plan (a drive unplugged, a share that
    // dropped). An empty library over a working one helps nobody.
    if exported.is_empty() && !report.failures.is_empty() {
        return Err(Error::AllTracksFailed {
            failures: report.failures,
        });
    }
    still_mounted()?;
    // Before the library is written, which may need the room (issue #465).
    remove_track_sidecars(plan, &mut report);

    let date = build::today();
    let mut model = build::build(
        &plan.library,
        &exported,
        &plan.selected,
        &plan.device_name,
        &date,
        plan.root,
    );
    if let Some(tags) = &plan.my_tags {
        tags.apply(&mut model, &exported);
    }
    model.preferences = plan.preferences.clone();
    if let Some(history) = &plan.player_history {
        report.history_dropped = history.carry_into(&mut model);
        report.history_plays = model.history_entries.len();
    }
    report.tracks_in_database = exported.len();
    let onelibrary = plan
        .onelibrary
        .then(|| onelibrary::write(&model, &exported));
    let pdb_path = rb_dir.join("export.pdb");
    // Beside the old one and renamed over it, so a full stick or a crash
    // leaves the stick with its old library rather than none.
    let pdb = pdb::write(&model).map_err(too_large)?;
    fsname::write_atomic(&pdb_path, &pdb).map_err(|err| Error::DeviceWrite {
        path: pdb_path,
        err,
    })?;
    if plan.my_tags.is_some() {
        let path = rb_dir.join(EXT_FILE);
        let written = pdb::write_ext(&model)
            .map_err(|e| e.to_string())
            .and_then(|ext| fsname::write_atomic(&path, &ext).map_err(|e| e.to_string()));
        match written {
            Ok(()) => report.my_tags_written = true,
            Err(e) => report.my_tags_error = Some(e),
        }
    }
    match onelibrary.map(|db| db.and_then(|db| replace_onelibrary(&rb_dir, &db, &mut report))) {
        Some(Ok(())) => report.onelibrary_written = true,
        Some(Err(e)) => {
            report.onelibrary_error = Some(format!("{e:#}"));
            remove_onelibrary(&rb_dir, &mut report);
        }
        None => remove_onelibrary(&rb_dir, &mut report),
    }

    if let Some(dir) = &plan.settings_dir {
        if let Err(e) = settings::copy_all(dir, &plan.settings_files, &library_dir) {
            report.unfinished.push(format!("My Settings: {e:#}"));
        }
    }
    if let settings::CustomImage::Copy(src) = &plan.custom_image {
        let written = std::fs::read(src)
            .and_then(|b| fsname::write_atomic(&plan.device.join(settings::CUSTOM_IMAGE), &b));
        match written {
            Ok(()) => report.custom_image_written = true,
            Err(e) => report
                .unfinished
                .push(format!("{}: {e}", settings::CUSTOM_IMAGE)),
        }
    }

    // `wanted` lacks the tracks that failed or whose source is missing, and
    // an earlier export may have left their files on the stick.
    report.sources_missing = plan.skipped.iter().filter(|s| s.source_missing).count();
    if plan.prune && (!report.failures.is_empty() || report.sources_missing > 0) {
        report.prune_skipped = true;
    } else if plan.prune {
        for root in [
            plan.device.join("Contents"),
            library_dir.join("USBANLZ"),
            library_dir.join("Artwork"),
        ] {
            report.pruned += prune_tree(&root, &wanted, &mut report.unfinished);
        }
    }
    remove_apple_double(&library_dir, false, &mut report);
    remove_apple_double(&rb_dir, false, &mut report);
    let image = report
        .custom_image_written
        .then_some(settings::CUSTOM_IMAGE);
    for name in ["Contents", plan.root.name()].into_iter().chain(image) {
        let sidecar = plan.device.join(format!("._{name}"));
        match remove_sidecar(&sidecar) {
            Ok(kept) => report.apple_double_kept += usize::from(kept),
            Err(e) => report.unfinished.push(not_removed(&sidecar, &e)),
        }
    }
    Ok(report)
}

/// Remove rekordbox's OneLibrary, `exportExt.pdb`, and sync baseline once our
/// `export.pdb` is on the stick, and not before: until then they match the
/// old one (issues #208, #402). Whichever of [`ONELIBRARY_FILES`] is there goes, also one rekordbox
/// wrote after the plan, except an `exportExt.pdb` this run wrote. A file the
/// system does not let us remove is counted, since an error would lose the
/// report of a run that has written `export.pdb`. Their `._` files go with
/// the `PIONEER/rekordbox` walk at the end of [`export`], under the rules of
/// #192.
fn remove_onelibrary(rb_dir: &Path, report: &mut Report) {
    for name in stale_files(report) {
        match fsname::remove_file(&rb_dir.join(name)) {
            Ok(()) => report.onelibrary_removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => report.onelibrary_kept += 1,
        }
    }
}

/// Put `db` on the stick as `exportLibrary.db`, after `export.pdb` like
/// [`remove_onelibrary`] and for the same reason. rekordbox's `-wal` and
/// `-shm` go first: SQLite would replay an old write-ahead log into the new
/// database. `exportExt.pdb` goes too unless this run wrote it, since it
/// lists rekordbox's My Tags for rekordbox's track ids, and so does the sync
/// baseline, which describes the library before ours.
fn replace_onelibrary(rb_dir: &Path, db: &[u8], report: &mut Report) -> anyhow::Result<()> {
    for name in stale_files(report).filter(|&n| n != onelibrary::FILE) {
        match fsname::remove_file(&rb_dir.join(name)) {
            Ok(()) => report.onelibrary_removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(anyhow::Error::new(e).context(format!("removing {name}"))),
        }
    }
    let path = rb_dir.join(onelibrary::FILE);
    fsname::write_atomic(&path, db).with_context(|| format!("writing {}", path.display()))
}

/// [`ONELIBRARY_FILES`] without the `exportExt.pdb` this run wrote.
fn stale_files(report: &Report) -> impl Iterator<Item = &'static str> {
    let written = report.my_tags_written;
    ONELIBRARY_FILES
        .into_iter()
        .filter(move |&n| !(written && n == EXT_FILE))
}

/// Hands out track indices to the workers that prepare tracks ahead of the
/// writer, at most `window` beyond the last track written, so a slow stick
/// does not pile up prepared tracks. Two workers already hide the decoding
/// behind the copy (352 generated tracks on an SSD image: 128 s to 54 s);
/// four gained another 5 to 10 s there, which a stick writing slower than
/// that image would not show.
struct Ahead {
    workers: usize,
    window: usize,
    total: usize,
    state: Mutex<(usize, usize, bool)>, // next, written, stopped
    moved: Condvar,
}

impl Ahead {
    fn new(total: usize) -> Self {
        let workers = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, 2)
            .min(total.max(1));
        Ahead {
            workers,
            window: workers * 2,
            total,
            state: Mutex::new((0, 0, false)),
            moved: Condvar::new(),
        }
    }

    fn take(&self) -> Option<usize> {
        let mut st = self.state.lock().unwrap();
        loop {
            let (next, written, stopped) = *st;
            if stopped || next >= self.total {
                return None;
            }
            if next < written + self.window {
                st.0 += 1;
                return Some(next);
            }
            st = self.moved.wait(st).unwrap();
        }
    }

    fn written(&self, n: usize) {
        self.state.lock().unwrap().1 = n;
        self.moved.notify_all();
    }

    fn stop(&self) {
        self.state.lock().unwrap().2 = true;
        self.moved.notify_all();
    }
}

/// Releases the workers however the writer leaves, so the scope can end.
struct StopOnDrop<'a>(&'a Ahead);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// A track's analysis files, audio and final `DeviceTrack`, computed ahead
/// of the stick writes (issue #160) from local files. `--cdjsafe` is the
/// exception: it looks at the MP3 the stick may already hold, and reads it
/// when that one can stay. `--artwork` only asks the stick whether a track's
/// files are there ([`artwork_on_stick`]).
struct Prepared {
    files: Vec<(FileKind, AnlzFile)>,
    device: DeviceTrack,
    generated: bool,
    seek_table: Option<SeekTable>,
    audio: Audio,
    artwork: Artwork,
    /// Packets of the source that did not decode.
    errors: Option<DecodeErrors>,
}

/// `--artwork`: what a track's four thumbnail files get.
enum Artwork {
    /// No picture in the audio, or no `--artwork`.
    None,
    /// The thumbnails of the picture in the audio.
    Made(artwork::Thumbnails),
    /// The files the stick holds from an earlier export stay, as long as
    /// [`write_track`] finds the audio there unchanged ([`artwork_on_stick`]).
    OnStick,
}

/// Where the audio written to the stick comes from.
enum Audio {
    /// The source file, byte for byte, unless the stick already holds the
    /// same bytes ([`write_track`] decides).
    Source,
    /// `--cdjsafe`: the MP3 encoded on the local disk ahead of the write.
    Transcoded(TempFile),
    /// `--cdjsafe`: a transcode already on the stick that still fits its
    /// source ([`transcode_on_stick`]), nothing to write.
    OnStick,
}

/// A file on the local disk, removed when dropped: a transcode that never
/// reaches the stick (a failure, a cancel) leaves nothing behind.
struct TempFile(PathBuf);

impl TempFile {
    fn new(ext: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        TempFile(std::env::temp_dir().join(format!(
            "baken-expressport-{}-{}.{ext}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn prepare(plan: &Plan, pt: &PlanTrack) -> anyhow::Result<Prepared> {
    let (audio, mp3, shift, errors) = if plan.cdjsafe {
        let (audio, mp3, made) = cdjsafe_audio(plan, pt)?;
        (audio, Some(mp3), made.shift, made.errors)
    } else {
        (Audio::Source, None, 0.0, None)
    };
    let mut prepared = prepare_analysis(plan, pt, shift)?;
    // `PVBR` describes the MP3 that ends up on the stick, whichever that is
    if let Some(mp3) = &mp3 {
        for (kind, file) in &mut prepared.files {
            match kind {
                FileKind::Dat => rewrite::set_pvbr(file, mp3),
                // `PVB2` describes FLAC seeking; it means nothing for an MP3
                FileKind::Ext => file.remove(flac::TAG),
                FileKind::TwoEx => {}
            }
        }
    }
    prepared.audio = audio;
    prepared.errors = prepared.errors.or(errors);
    if plan.artwork {
        prepared.artwork = if artwork_on_stick(plan, pt, &prepared.audio) {
            Artwork::OnStick
        } else {
            artwork::for_file(&pt.source).map_or(Artwork::None, Artwork::Made)
        };
    }
    Ok(prepared)
}

/// Whether the stick already holds this track's artwork: its `export.pdb`
/// names an image for the track, the four files are there, and so is the
/// audio they were made from, by its size here and by its bytes in
/// [`write_track`]. Decoding and scaling every cover again was nearly all of
/// an export that copies nothing (issue #367); a handful of `stat` calls on
/// the stick take its place. A picture replaced inside the audio changes the
/// file, which is then copied and its thumbnails made anew.
fn artwork_on_stick(plan: &Plan, pt: &PlanTrack, audio: &Audio) -> bool {
    let Some(&id) = plan.artwork_ids.get(&pt.device.usb_path) else {
        return false;
    };
    let len = |path: &str| {
        std::fs::metadata(device_path(&plan.device, path))
            .map(|m| m.len())
            .ok()
    };
    let audio_there = match audio {
        Audio::OnStick => true,
        Audio::Source => len(&pt.device.usb_path) == Some(pt.device.file_size),
        Audio::Transcoded(_) => false,
    };
    audio_there
        && artwork::files(plan.root, id)
            .iter()
            .all(|(path, _)| len(path).is_some_and(|n| n > 0))
}

/// `--cdjsafe`: the MP3 for the stick, its frames, and by how many seconds
/// it plays later than the source (what the analysis has to move by, issue
/// #374). It is encoded here on the worker so that the encoder never
/// waits for the stick and the stick sees one plain copy (issue #197). A
/// source that is already 320 kbps CBR MP3 goes as it is, and a copy of it
/// already on the stick is judged by its bytes in [`write_track`] like any
/// copied track. A transcode already on the stick is kept only when it still
/// fits its source (issue #231).
fn cdjsafe_audio(plan: &Plan, pt: &PlanTrack) -> anyhow::Result<(Audio, Mp3Audio, Transcoded)> {
    let unread = |shift| Transcoded {
        shift,
        errors: None,
    };
    let info = baken_core::cdjsafe::probe(&pt.source)?;
    if info.is_compatible_mp3() {
        // The stick's own transcode standing in for a source that is away
        // (issue #291) still plays later than the source the analysis is of.
        let shift = match pt.source_offline {
            true => baken_core::cdjsafe::shift_of(&pt.source).unwrap_or(0.0),
            false => 0.0,
        };
        return Ok((
            Audio::Source,
            rewrite::mp3_audio(&pt.source)?,
            unread(shift),
        ));
    }
    let shift = baken_core::cdjsafe::shift_for(&pt.source, &info);
    if let Some(mp3) = transcode_on_stick(plan, pt, shift) {
        return Ok((Audio::OnStick, mp3, unread(shift)));
    }
    let tmp = TempFile::new("mp3");
    let made = baken_core::cdjsafe::transcode(&pt.source, &tmp.0)?;
    let mp3 = rewrite::mp3_audio(&tmp.0)?;
    Ok((Audio::Transcoded(tmp), mp3, made))
}

/// How much later than the source's last change a transcode on the stick
/// must have been written to be kept. FAT stores local time in 2 s steps,
/// rounded down, which only ever makes the stick file look older. But macOS
/// converts every FAT time with the UTC offset in force at that moment,
/// whatever the file's date (measured on FSKit), so once the clocks go back
/// an hour every file on the stick looks an hour newer than it is. A trip
/// west across more than one time zone does the same by more and is not
/// covered. Too large a margin costs a transcode; too small a one keeps audio
/// the source no longer has.
const TRANSCODE_MARGIN: Duration = Duration::from_secs(60 * 60);

/// Whether `dest` was written at least [`TRANSCODE_MARGIN`] after `source`
/// last changed; `false` when either time cannot be read.
fn newer_than_source(dest: &Path, source: &Path) -> bool {
    let modified = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified());
    match (modified(dest), modified(source)) {
        (Ok(written), Ok(changed)) => written
            .duration_since(changed)
            .is_ok_and(|d| d >= TRANSCODE_MARGIN),
        _ => false,
    }
}

/// The frames of the transcode already on the stick, when it can stay: it was
/// written at least [`TRANSCODE_MARGIN`] after the source last changed (a
/// headroom run, a re-rip), it notes the `shift` a transcode of the source
/// gets today (up to 4.14.0 transcodes were made another way and say
/// nothing, issue #374; up to 4.15 a LAME VBR source or one whose header
/// frame rekordbox skips got the other value, issue #400), its own header
/// frame is one rekordbox plays (an ffmpeg up to 9.0 wrote one it skips, so
/// that MP3 plays 1152 samples earlier than its note says), and it is a whole
/// 320 kbps CBR MP3 at 44.1 kHz, not a copy cut short by an interrupted export
/// or a file another export left there. The stick file is only read once its
/// time says it may stay.
fn transcode_on_stick(plan: &Plan, pt: &PlanTrack, shift: f64) -> Option<Mp3Audio> {
    let dest = device_path(&plan.device, &pt.device.usb_path);
    if !newer_than_source(&dest, &pt.source) {
        return None;
    }
    if baken_core::cdjsafe::shift_of(&dest)? != shift {
        return None;
    }
    let mp3 = rewrite::mp3_audio(&dest).ok()?;
    let played = mp3.header.is_some_and(|h| h.played && h.counted);
    (played && mp3.complete && mp3.sample_rate == 44100 && mp3.kbps() == Some(320)).then_some(mp3)
}

/// The analysis files: rekordbox's own rewritten for the stick, or generated
/// from the audio. `--cdjsafe` sets `PVBR` afterwards, in [`prepare`], and
/// its MP3 plays `shift` seconds later than the source, so grid, cues and
/// scrolling waveforms move by that much (issue #374).
fn prepare_analysis(plan: &Plan, pt: &PlanTrack, shift: f64) -> anyhow::Result<Prepared> {
    let track = match shift > 0.0 {
        true => std::borrow::Cow::Owned(pt.device.track.delayed(shift)),
        false => std::borrow::Cow::Borrowed(&pt.device.track),
    };
    let Some(entry) = &pt.anlz else {
        let mp3 = if pt.device.file_type == pdb::rows::FILE_TYPE_MP3 && !plan.cdjsafe {
            Some(rewrite::mp3_audio(&pt.source)?)
        } else {
            None
        };
        let audio = generate::measure_delayed(&pt.source, shift)?;
        let mut files = generate::build_files(&track, &pt.device.usb_path, &audio, mp3.as_ref());
        if pt.device.file_type == pdb::rows::FILE_TYPE_FLAC {
            add_seek_table(&mut files[1], &pt.source);
        }
        return Ok(Prepared {
            files: FileKind::ALL.into_iter().zip(files).collect(),
            device: with_measured(&pt.device, &audio, mp3),
            generated: true,
            errors: audio.errors,
            seek_table: None,
            audio: Audio::Source,
            artwork: Artwork::None,
        });
    };
    let mut files = Vec::new();
    let mut seek_table = None;
    for kind in FileKind::ALL {
        let Some(mut file) = read_optional(&entry.sibling(kind.extension()))? else {
            if kind != FileKind::TwoEx {
                anyhow::bail!(
                    "analysis file .{} missing next to {}",
                    kind.extension(),
                    entry.dat.display()
                );
            }
            continue;
        };
        rewrite::prepare(
            &mut file,
            kind,
            &pt.device.usb_path,
            &track.cues,
            track.grid_bpm(),
        );
        rewrite::delay(&mut file, kind, shift);
        if kind == FileKind::Ext && pt.device.file_type == pdb::rows::FILE_TYPE_FLAC {
            seek_table = refresh_seek_table(&mut file, &pt.source);
        }
        files.push((kind, file));
    }
    Ok(Prepared {
        files,
        device: pt.device.clone(),
        generated: false,
        errors: None,
        seek_table,
        audio: Audio::Source,
        artwork: Artwork::None,
    })
}

/// What became of a FLAC seek table that no longer fit its file.
enum SeekTable {
    Rebuilt,
    Dropped,
}

/// rekordbox's FLAC seek table points into the file it analysed (issue
/// #219). Checked again here rather than taken from the plan, since the file
/// may have changed since: one that no longer fits is replaced by the table
/// built from the file. A file whose frames cannot all be found loses it
/// rather than send the player to the wrong bytes. An analysis without one
/// gets one when the file now allows it (see [`add_seek_table`]).
fn refresh_seek_table(ext: &mut AnlzFile, source: &Path) -> Option<SeekTable> {
    let Some(table) = ext.find_mut(flac::TAG) else {
        add_seek_table(ext, source);
        return None;
    };
    if !flac::is_stale(table, source).unwrap_or(false) {
        return None;
    }
    match flac::seek_table(source) {
        Ok(fresh) => {
            *table = fresh;
            Some(SeekTable::Rebuilt)
        }
        Err(_) => {
            ext.remove(flac::TAG);
            Some(SeekTable::Dropped)
        }
    }
}

/// Give a FLAC's `.EXT` the seek table rekordbox writes, after `PWV4` and
/// before `PSSI`, as rekordbox places it (issue #375). Without one a
/// CDJ-2000NXS2 loaded such FLACs slowly and wrote a partial table of its
/// own onto the stick (rbxport PR 828). rekordbox writes none for a FLAC
/// whose STREAMINFO gives no sample count (an encode piped through ffmpeg:
/// 22 of the 30 FLACs it left without one on the library drive, 7 more
/// rewritten since, 1 unreadable), and neither does [`flac::seek_table`].
fn add_seek_table(ext: &mut AnlzFile, source: &Path) {
    let Ok(table) = flac::seek_table(source) else {
        return;
    };
    let at = ext
        .sections
        .iter()
        .position(|s| &s.tag == b"PSSI")
        .unwrap_or(ext.sections.len());
    ext.sections.insert(at, table);
}

/// Everything that touches the stick, one track at a time in plan order. The
/// returned track carries the size of the audio file as it is on the stick.
fn write_track(
    plan: &Plan,
    pt: &PlanTrack,
    mut prepared: Prepared,
    artwork_ids: &mut ArtworkIds,
    report: &mut Report,
) -> anyhow::Result<DeviceTrack> {
    let dest = device_path(&plan.device, &pt.device.usb_path);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(StickError::at(parent))?;
    }
    let existing = std::fs::metadata(&dest).ok().map(|m| m.len());
    let kept_before = report.kept;
    prepared.device.file_size = match (&prepared.audio, existing) {
        (Audio::OnStick, Some(size)) => {
            report.kept += 1;
            size
        }
        (Audio::OnStick, None) => {
            anyhow::bail!("{} disappeared from the stick", dest.display())
        }
        (Audio::Transcoded(mp3), _) => {
            let size = copy_audio(&mp3.0, &dest)?;
            report.transcoded += 1;
            size
        }
        (Audio::Source, Some(size))
            if size == pt.device.file_size && same_pieces(&pt.source, &dest, size) =>
        {
            report.kept += 1;
            size
        }
        (Audio::Source, _) => {
            let size = copy_audio(&pt.source, &dest)?;
            report.copied += 1;
            size
        }
    };
    let anlz_dir = device_path(&plan.device, &pt.device.anlz_dir);
    std::fs::create_dir_all(&anlz_dir).map_err(StickError::at(&anlz_dir))?;
    for (kind, file) in &prepared.files {
        let path = device_path(&plan.device, &pt.device.anlz_path(kind.extension()));
        write_anlz(&path, &file.to_bytes(), report).map_err(StickError::at(&path))?;
    }
    if prepared.generated {
        report.anlz_generated += 1;
    }
    match prepared.seek_table {
        Some(SeekTable::Rebuilt) => report.seek_tables_rebuilt += 1,
        Some(SeekTable::Dropped) => report.seek_tables_dropped += 1,
        None => {}
    }
    // Last, so that a track failing above takes no id. One image per track
    // as rekordbox writes them, even for the tracks of one album.
    let art = match std::mem::replace(&mut prepared.artwork, Artwork::None) {
        Artwork::None => None,
        Artwork::Made(art) => Some(art),
        Artwork::OnStick => {
            let audio_kept = report.kept > kept_before;
            match audio_kept.then(|| artwork_ids.kept(&pt.device.usb_path)) {
                Some(Some(id)) => {
                    report.artwork += 1;
                    report.artwork_unchanged += if plan.onelibrary {
                        match_b_files(plan, id)?
                    } else {
                        4
                    };
                    prepared.device.artwork_id = id;
                    None
                }
                // the audio was copied after all, or another track took the id
                _ => artwork::for_file(&pt.source),
            }
        }
    };
    if let Some(art) = &art {
        let id = artwork_ids.assign(&pt.device.usb_path);
        for (path, medium) in artwork::files(plan.root, id) {
            let path = device_path(&plan.device, &path);
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(StickError::at(dir))?;
            }
            let bytes = if medium { &art.medium } else { &art.small };
            if !write_if_changed(&path, bytes).map_err(StickError::at(&path))? {
                report.artwork_unchanged += 1;
            }
        }
        report.artwork += 1;
        prepared.device.artwork_id = id;
    }
    Ok(prepared.device)
}

/// Makes the `b` files of image `id`, which OneLibrary names, hold what its
/// `a` files hold, which `export.pdb` names, and returns how many of the four
/// stayed. rekordbox can number the images of its two libraries apart, and
/// then `b<id>.jpg` is another track's cover (issue #470). Equal small files
/// and medium ones of one length are the same picture; the medium ones are
/// not read for it.
fn match_b_files(plan: &Plan, id: u32) -> anyhow::Result<usize> {
    let [a, a_m, b, b_m] =
        artwork::files(plan.root, id).map(|(path, _)| device_path(&plan.device, &path));
    let len = |path: &Path| std::fs::metadata(path).ok().map(|m| m.len());
    let small = std::fs::read(&a).map_err(StickError::at(&a))?;
    if len(&a_m) == len(&b_m) && std::fs::read(&b).is_ok_and(|b| b == small) {
        return Ok(4);
    }
    let medium = std::fs::read(&a_m).map_err(StickError::at(&a_m))?;
    let mut kept = 2;
    for (path, bytes) in [(&b, small), (&b_m, medium)] {
        if !write_if_changed(path, &bytes).map_err(StickError::at(path))? {
            kept += 1;
        }
    }
    Ok(kept)
}

/// Artwork ids for one run. A track keeps the id it has on the stick, so
/// that its four files there are already the right ones; a new picture gets
/// an id above every one the stick uses. Handing them out 1, 2, 3 in track
/// order instead shifted every later id when one track came or went, and the
/// next run rewrote all their files (issue #290).
struct ArtworkIds<'a> {
    on_stick: &'a HashMap<String, u32>,
    taken: HashSet<u32>,
    next: u32,
}

impl<'a> ArtworkIds<'a> {
    fn new(on_stick: &'a HashMap<String, u32>) -> Self {
        ArtworkIds {
            on_stick,
            taken: HashSet::new(),
            next: on_stick.values().max().map_or(1, |&max| max + 1),
        }
    }

    /// The id the track has on the stick, unless another track took it.
    fn kept(&mut self, usb_path: &str) -> Option<u32> {
        let id = *self.on_stick.get(usb_path)?;
        self.taken.insert(id).then_some(id)
    }

    fn assign(&mut self, usb_path: &str) -> u32 {
        match self.kept(usb_path) {
            Some(id) => id,
            None => {
                self.next += 1;
                self.next - 1
            }
        }
    }
}

/// Whether `a` and `b`, both `len` bytes long, hold the same 64 KiB at the
/// start, in the middle and at the end. A file that only kept its size
/// differs there: native MP3 and AAC gain (`baken headroom`) rewrites every
/// frame in place, PCM gain every sample, and an edit inside the ID3 padding
/// the start (issue #231). Three pieces rather than one, since a large cover
/// can fill the first 64 KiB and an MP4 index the last. Comparing whole files
/// would read every kept track back from the stick, the slow end of an export.
fn same_pieces(a: &Path, b: &Path, len: u64) -> bool {
    fn pieces(path: &Path, len: u64) -> std::io::Result<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        let piece = len.min(64 << 10);
        let mut file = std::fs::File::open(path)?;
        let mut out = vec![0; 3 * piece as usize];
        for (at, buf) in [0, (len - piece) / 2, len - piece]
            .into_iter()
            .zip(out.chunks_mut(piece.max(1) as usize))
        {
            file.seek(SeekFrom::Start(at))?;
            file.read_exact(buf)?;
        }
        Ok(out)
    }
    let Ok(source) = pieces(a, len) else {
        return false;
    };
    pieces(b, len).is_ok_and(|stick| stick == source)
}

/// Write an analysis file unless the stick already holds exactly these bytes.
/// A re-run after a playlist change then writes only what changed, and on a
/// USB stick writing is what takes the time.
fn write_anlz(path: &Path, bytes: &[u8], report: &mut Report) -> std::io::Result<()> {
    if write_if_changed(path, bytes)? {
        report.anlz_files += 1;
    } else {
        report.anlz_unchanged += 1;
    }
    Ok(())
}

/// Write `bytes` to `path` unless it holds them already; `true` if written.
/// A file of another size is not read back first (issue #290).
fn write_if_changed(path: &Path, bytes: &[u8]) -> std::io::Result<bool> {
    let same_size = std::fs::metadata(path).is_ok_and(|m| m.len() == bytes.len() as u64);
    if same_size && std::fs::read(path).is_ok_and(|old| old == bytes) {
        return Ok(false);
    }
    std::fs::write(path, bytes)?;
    Ok(true)
}

/// Copy the audio of `src` to `dst`: the bytes only, no extended attributes,
/// ACL, mode or times. `std::fs::copy` carries those over, and on a FAT stick
/// every source xattr then becomes a `._` file next to the track. A reader
/// thread keeps up to three 4 MiB pieces ahead of the writes, so a slow
/// source (a NAS, an HDD) overlaps a slow stick instead of adding to it
/// (issue #196). Returns the bytes written.
///
/// A copy that fails removes what it wrote: under the track's name a partial
/// file passes for the track on the next run (issue #233). Errors writing
/// `dst` are [`StickError`]s, errors reading `src` are not.
fn copy_audio(src: &Path, dst: &Path) -> anyhow::Result<u64> {
    use std::io::{Read, Write};
    const PIECE: usize = 4 << 20;
    let mut reader = std::fs::File::open(src)?;
    let mut writer = std::fs::File::create(dst).map_err(StickError::at(dst))?;
    let (tx, rx) = mpsc::sync_channel::<std::io::Result<Vec<u8>>>(3);
    let copied = std::thread::scope(|s| {
        s.spawn(move || loop {
            let mut piece = vec![0u8; PIECE];
            let sent = match reader.read(&mut piece) {
                Ok(0) => break,
                Ok(n) => {
                    piece.truncate(n);
                    tx.send(Ok(piece))
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                    break;
                }
            };
            if sent.is_err() {
                break;
            }
        });
        let mut written = 0u64;
        for piece in rx {
            let piece = piece?;
            writer.write_all(&piece).map_err(StickError::at(dst))?;
            written += piece.len() as u64;
        }
        Ok(written)
    });
    if copied.is_err() {
        drop(writer);
        let _ = fsname::remove_file(dst);
    }
    copied
}

/// Fill in what the XML left at 0 from the audio a generated-analysis track
/// was just decoded from (#167); a value rekordbox wrote always stays. The
/// rules follow what rekordbox writes: MP3 the audio-frame rate, lossless the
/// PCM rate (`1411`, `2116`, `1536`), length truncated to whole seconds.
fn with_measured(dt: &DeviceTrack, audio: &Measured, mp3: Option<Mp3Audio>) -> DeviceTrack {
    use pdb::rows::{FILE_TYPE_AIFF, FILE_TYPE_ALAC, FILE_TYPE_FLAC, FILE_TYPE_WAV};
    let mut dt = dt.clone();
    let secs = audio.duration_ms() / 1000.0;
    if audio.sample_rate == 0 || secs <= 0.0 {
        return dt;
    }
    if dt.sample_rate == 0 {
        dt.sample_rate = audio.sample_rate;
    }
    if dt.bitrate == 0 {
        let lossless = [
            FILE_TYPE_FLAC,
            FILE_TYPE_WAV,
            FILE_TYPE_AIFF,
            FILE_TYPE_ALAC,
        ]
        .contains(&dt.file_type);
        dt.bitrate = match mp3.and_then(|m| m.kbps()) {
            Some(kbps) => kbps,
            None if lossless => {
                (audio.sample_rate as u64 * dt.sample_depth as u64 * audio.channels as u64 / 1000)
                    as u32
            }
            None => (dt.file_size as f64 * 8.0 / secs / 1000.0).round() as u32,
        };
    }
    if dt.track.total_time == 0 {
        dt.track.total_time = secs as u32;
    }
    dt
}

/// Delete files under `root` not in `keep`, then empty directories, and return
/// the number of files deleted. Paths are compared in NFC: on macOS 26
/// `read_dir` lists an ExFAT or FAT stick's names in NFD whatever form they
/// were written in, and the stick is written in the XML's NFC (issue #154).
/// Case is ignored too: FAT, exFAT, and HFS+ keep a folder under the case it
/// was created with, so a track whose artist is now spelled `DJ Foo` lives
/// in the `Dj Foo` an earlier export made (issue #316). [`Layout`] never
/// gives two tracks paths that differ only in case, so on a case-sensitive
/// stick this keeps at most a file too many.
///
/// A `._X` AppleDouble file is decided by its `X`: left alone while `X` stays,
/// since a sandboxed caller may not remove it then (issue #192), and removed
/// once `X` is gone, unless the volume already dropped it together with `X`.
fn prune_tree(root: &Path, keep: &HashSet<PathBuf>, errors: &mut Vec<String>) -> usize {
    /// Component by component, so that a kept `E:\Contents/A/x.mp3` (a
    /// stick path joined onto a drive) and the `E:\Contents\A\x.mp3` that
    /// `read_dir` lists are one path on Windows (issue #373); NFC and
    /// lowercase for #316.
    fn key(path: &Path) -> String {
        fsname::nfc(path)
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect::<Vec<_>>()
            .join("/")
    }
    struct Walk<'a> {
        keep: HashSet<String>,
        removed: usize,
        errors: &'a mut Vec<String>,
    }
    impl Walk<'_> {
        /// Whether `dir` is empty afterwards. What cannot be read or removed
        /// is noted and stays, and the walk goes on (issue #322).
        fn dir(&mut self, dir: &Path) -> bool {
            let entries = match std::fs::read_dir(dir) {
                Ok(entries) => entries,
                Err(e) => {
                    self.errors
                        .push(format!("could not read {}: {e}", dir.display()));
                    return false;
                }
            };
            let mut empty = true;
            let mut sidecars = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    empty &= self.dir(&path) && self.gone(&path, fsname::remove_dir(&path));
                } else if let Some(name) = entry.file_name().to_string_lossy().strip_prefix("._") {
                    sidecars.push((path.clone(), dir.join(name)));
                } else if self.keep.contains(&key(&path)) {
                    empty = false;
                } else if self.gone(&path, fsname::remove_file(&path)) {
                    self.removed += 1;
                } else {
                    empty = false;
                }
            }
            for (sidecar, of) in sidecars {
                let kept = of.symlink_metadata().is_ok()
                    || match remove_sidecar(&sidecar) {
                        Ok(kept) => kept,
                        Err(e) => !self.gone(&sidecar, Err(e)),
                    };
                empty &= !kept;
            }
            empty
        }

        fn gone(&mut self, path: &Path, result: std::io::Result<()>) -> bool {
            if let Err(e) = &result {
                self.errors.push(not_removed(path, e));
            }
            result.is_ok()
        }
    }
    let mut walk = Walk {
        keep: keep.iter().map(|p| key(p)).collect(),
        removed: 0,
        errors,
    };
    if root.is_dir() {
        walk.dir(root);
    }
    walk.removed
}

fn not_removed(path: &Path, e: &std::io::Error) -> String {
    format!("could not remove {}: {e}", path.display())
}

/// Remove the `._` files beside the tracks' audio, analysis and artwork.
/// Only files written in this run can have gained one, so the big trees are
/// walked only when something was written into them. Copying the audio without
/// xattrs ([`copy_audio`]) does not make the walk unnecessary: macOS adds
/// `com.apple.provenance` to every file a process under a third-party app (a
/// terminal, Zed) creates, and FAT keeps that in a `._` file too (issue #196).
fn remove_track_sidecars(plan: &Plan, report: &mut Report) {
    let library_dir = plan.device.join(plan.root.name());
    for (dir, written) in [
        (
            plan.device.join("Contents"),
            report.copied + report.transcoded,
        ),
        (library_dir.join("USBANLZ"), report.anlz_files),
        (library_dir.join("Artwork"), report.artwork),
    ] {
        if written > 0 || plan.prune {
            remove_apple_double(&dir, true, report);
        }
    }
}

/// macOS leaves `._*` AppleDouble files on FAT volumes; Linux-based players trip on them.
/// Those the system refuses to remove are counted in `report.apple_double_kept`.
fn remove_apple_double(root: &Path, recursive: bool, report: &mut Report) {
    fn walk(dir: &Path, recursive: bool, report: &mut Report) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                if recursive {
                    walk(&path, recursive, report)?;
                }
            } else if entry.file_name().to_string_lossy().starts_with("._") {
                match remove_sidecar(&path) {
                    Ok(kept) => report.apple_double_kept += usize::from(kept),
                    Err(e) => report.unfinished.push(not_removed(&path, &e)),
                }
            }
        }
        Ok(())
    }
    if root.is_dir() {
        if let Err(e) = walk(root, recursive, report) {
            report
                .unfinished
                .push(format!("could not read {}: {e}", root.display()));
        }
    }
}

/// Remove an AppleDouble file; `Ok(true)` when the system refused. Inside the
/// App Sandbox every file the app writes carries `com.apple.quarantine`, which
/// FAT stores in `._X`, and unlinking `._X` while `X` exists is refused as an
/// attribute change on `X` (issue #192). Already gone is fine: it goes with `X`.
fn remove_sidecar(path: &Path) -> std::io::Result<bool> {
    match fsname::remove_file(path) {
        Ok(()) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Ok(true),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_fat_rules_out_a_file_of_4_gib() {
        use volume::FileSystem;
        assert!(!too_large_for(Some(&FileSystem::Fat), FAT_FILE_LIMIT - 1));
        assert!(too_large_for(Some(&FileSystem::Fat), FAT_FILE_LIMIT));
        assert!(!too_large_for(Some(&FileSystem::ExFat), FAT_FILE_LIMIT));
        assert!(!too_large_for(Some(&FileSystem::HfsPlus), u64::MAX));
        assert!(!too_large_for(None, u64::MAX));
    }

    #[test]
    fn a_mount_root_is_known_by_its_device_alone() {
        let start = Some((7, 2));
        assert!(same_device(true, start, Some((7, 2))));
        assert!(same_device(true, start, Some((7, 99))));
        assert!(!same_device(true, start, Some((1, 2))));
        assert!(!same_device(true, start, None));
        assert!(same_device(false, start, Some((7, 2))));
        assert!(!same_device(false, start, Some((7, 99))));
        assert!(!same_device(false, start, Some((1, 2))));
        assert!(!same_device(false, start, None));
    }
    use pdb::rows::{FILE_TYPE_FLAC, FILE_TYPE_M4A, FILE_TYPE_MP3, FILE_TYPE_WAV};

    fn track(file_type: u16, sample_depth: u16) -> DeviceTrack {
        DeviceTrack {
            track: collection::Track::default(),
            usb_path: String::new(),
            anlz_dir: String::new(),
            anlz_index: 0,
            file_size: 8_000_000,
            sample_depth,
            file_type,
            bitrate: 0,
            sample_rate: 0,
            artwork_id: 0,
        }
    }

    /// 200.5 seconds of stereo at 44.1 kHz.
    fn audio() -> Measured {
        Measured {
            errors: None,
            sample_rate: 44100,
            channels: 2,
            frames: 44100 * 401 / 2,
            ..Default::default()
        }
    }

    /// Issue #375: a FLAC's `.EXT` gets rekordbox's seek table before
    /// `PSSI`, unless STREAMINFO has no sample count (a piped encode), for
    /// which rekordbox writes none either. Needs ffmpeg.
    #[test]
    fn a_flac_without_a_seek_table_gets_one_where_rekordbox_puts_it() {
        use crate::anlz::section::section;
        let dir = std::env::temp_dir().join(format!("baken-pvb2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (file, piped) = (dir.join("file.flac"), dir.join("piped.flac"));
        let encode = |to_stdout: bool, path: &Path| {
            let mut cmd = std::process::Command::new("ffmpeg");
            cmd.args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i"])
                .args(["sine=frequency=440:duration=3", "-c:a", "flac"]);
            if to_stdout {
                let out = cmd.args(["-f", "flac", "-"]).output().ok()?;
                std::fs::write(path, out.stdout).ok()
            } else {
                cmd.arg(path).status().ok()?.success().then_some(())
            }
        };
        if encode(false, &file).is_none() || encode(true, &piped).is_none() {
            eprintln!("ffmpeg not available, skipping");
            return;
        }
        let ext = || AnlzFile {
            header_tail: [0; 16],
            sections: vec![section(b"PWV4", 24, &[]), section(b"PSSI", 32, &[])],
        };
        let tags = |f: &AnlzFile| {
            f.sections
                .iter()
                .map(|s| s.tag_str().to_string())
                .collect::<Vec<_>>()
        };

        let mut with = ext();
        add_seek_table(&mut with, &file);
        assert_eq!(tags(&with), ["PWV4", "PVB2", "PSSI"]);
        assert_eq!(
            with.find(flac::TAG),
            Some(&flac::seek_table(&file).unwrap())
        );

        let mut without = ext();
        add_seek_table(&mut without, &piped);
        assert_eq!(tags(&without), ["PWV4", "PSSI"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A folder keeps the case an earlier export created it with (#316).
    #[test]
    fn prune_keeps_a_file_whose_path_differs_only_in_case() {
        let root = std::env::temp_dir().join(format!("baken-prune-case-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for f in ["Dj Foo/Album/One.wav", "Dj Foo/Album/stale.wav"] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"x").unwrap();
        }
        let keep = HashSet::from([root.join("DJ Foo/Album/one.wav")]);
        assert_eq!(prune_tree(&root, &keep, &mut Vec::new()), 1);
        assert!(root.join("Dj Foo/Album/One.wav").exists());
        assert!(!root.join("Dj Foo/Album/stale.wav").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Issue #322: one file that cannot go does not end the walk.
    #[cfg(unix)]
    #[test]
    fn prune_goes_on_past_a_file_it_cannot_remove() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("baken-prune-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for f in ["A/locked/stale.wav", "B/stale.wav"] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"x").unwrap();
        }
        let locked = root.join("A/locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();

        let mut errors = Vec::new();
        let removed = prune_tree(&root, &HashSet::new(), &mut errors);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(removed, 1);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("stale.wav"), "{errors:?}");
        assert!(locked.join("stale.wav").exists() && !root.join("B").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// On a plain filesystem `._X` stays when `X` is removed, so prune has to
    /// remove it itself, and must leave the `._X` of a kept `X` alone (#192).
    #[test]
    fn prune_decides_a_sidecar_by_its_file() {
        let root = std::env::temp_dir().join(format!("baken-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let files = [
            "Artist/Album/kept.wav",
            "Artist/Album/._kept.wav",
            "Artist/Album/gone.wav",
            "Artist/Album/._gone.wav",
            "Artist/Old/gone.flac",
            "Artist/Old/._gone.flac",
            "Artist/._Old",
            "Orphan/._nothing.wav",
        ];
        for f in files {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"x").unwrap();
        }
        let keep = HashSet::from([root.join("Artist/Album/kept.wav")]);
        assert_eq!(prune_tree(&root, &keep, &mut Vec::new()), 2);
        let mut left: Vec<_> = files
            .iter()
            .filter(|f| root.join(f).exists())
            .copied()
            .collect();
        left.sort();
        assert_eq!(left, ["Artist/Album/._kept.wav", "Artist/Album/kept.wav"]);
        assert!(!root.join("Artist/Old").exists() && !root.join("Orphan").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The system may add `com.apple.provenance` to any file a process
    /// creates, so only the named attribute tells whether the copy carried one.
    #[cfg(target_os = "macos")]
    fn has_xattr(path: &Path, name: &str) -> bool {
        let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        let name = std::ffi::CString::new(name).unwrap();
        unsafe { libc::getxattr(c.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0, 0, 0) >= 0 }
    }

    /// Longer than one piece and not a multiple of it; on macOS the source
    /// carries an xattr, which must not reach the copy (a `._` file on FAT).
    #[test]
    fn copy_audio_copies_the_bytes_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("baken-copy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let data: Vec<u8> = (0..(9usize << 20) + 12345)
            .map(|i| (i % 251) as u8)
            .collect();
        let src = dir.join("src.wav");
        std::fs::write(&src, &data).unwrap();
        #[cfg(target_os = "macos")]
        {
            let c = std::ffi::CString::new(src.to_str().unwrap()).unwrap();
            let name = std::ffi::CString::new("ninja.tyna.test").unwrap();
            let r = unsafe {
                libc::setxattr(
                    c.as_ptr(),
                    name.as_ptr(),
                    b"1".as_ptr() as *const _,
                    1,
                    0,
                    0,
                )
            };
            assert_eq!(r, 0);
            assert!(has_xattr(&src, "ninja.tyna.test"));
        }
        let dst = dir.join("dst.wav");
        assert_eq!(copy_audio(&src, &dst).unwrap(), data.len() as u64);
        assert!(std::fs::read(&dst).unwrap() == data);
        #[cfg(target_os = "macos")]
        assert!(!has_xattr(&dst, "ninja.tyna.test"));
        std::fs::write(&src, b"").unwrap();
        assert_eq!(copy_audio(&src, &dst).unwrap(), 0);
        assert_eq!(std::fs::metadata(&dst).unwrap().len(), 0);
        assert!(copy_audio(&dir.join("missing.wav"), &dst).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A difference in any of the three pieces counts, one between them does
    /// not; a file shorter than `len` or missing differs.
    #[test]
    fn same_pieces_compares_start_middle_and_end() {
        let dir = std::env::temp_dir().join(format!("baken-pieces-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a"), dir.join("b"));
        let data: Vec<u8> = (0..1_000_000usize).map(|i| (i % 251) as u8).collect();
        std::fs::write(&a, &data).unwrap();
        let differs_at = |at: usize| {
            let mut other = data.clone();
            other[at] ^= 1;
            std::fs::write(&b, &other).unwrap();
            !same_pieces(&a, &b, data.len() as u64)
        };
        let middle = (data.len() - (64 << 10)) / 2;
        for at in [
            0,
            65535,
            middle,
            middle + 65535,
            data.len() - 65536,
            data.len() - 1,
        ] {
            assert!(differs_at(at), "{at}");
        }
        for at in [65536, middle - 1, middle + 65536, data.len() - 65537] {
            assert!(!differs_at(at), "{at}");
        }
        std::fs::write(&b, &data[..data.len() - 1]).unwrap();
        assert!(!same_pieces(&a, &b, data.len() as u64));
        assert!(!same_pieces(&a, &dir.join("missing"), data.len() as u64));
        for small in [&b"x"[..], b""] {
            std::fs::write(&a, small).unwrap();
            std::fs::write(&b, small).unwrap();
            assert!(same_pieces(&a, &b, small.len() as u64));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A failed copy, here a source that cannot be read, removes the
    /// half-written file instead of leaving it under the track's name.
    #[cfg(unix)]
    #[test]
    fn a_failed_copy_leaves_no_partial_file() {
        let dir = std::env::temp_dir().join(format!("baken-partial-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("unreadable")).unwrap();
        let dst = dir.join("dst.mp3");
        std::fs::write(&dst, b"an earlier version").unwrap();
        let err = copy_audio(&dir.join("unreadable"), &dst).unwrap_err();
        let left = dst.exists();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!left);
        // a source that fails is not the stick failing
        assert!(err.downcast_ref::<StickError>().is_none());
    }

    #[test]
    fn only_errors_about_the_whole_stick_end_the_run() {
        use std::io::{Error as IoError, ErrorKind};
        let stick = |err| {
            anyhow::Error::from(StickError {
                path: PathBuf::from("/Volumes/USB/x"),
                err,
            })
            .downcast::<StickError>()
            .unwrap()
            .ends_the_run()
        };
        assert!(stick(IoError::from(ErrorKind::StorageFull)));
        assert!(stick(IoError::from(ErrorKind::ReadOnlyFilesystem)));
        assert!(!stick(IoError::from(ErrorKind::NotFound)));
        assert!(!stick(IoError::from(ErrorKind::PermissionDenied)));
        assert!(!stick(IoError::from(ErrorKind::InvalidFilename)));
        #[cfg(unix)]
        for (errno, ends) in [
            (libc::ENOSPC, true),
            (libc::EIO, true),
            (libc::ENXIO, true),
            (libc::ENODEV, true),
            (libc::EROFS, true),
            (libc::ENOENT, false),
            (libc::ENAMETOOLONG, false),
            (libc::EFBIG, false),
        ] {
            assert_eq!(stick(IoError::from_raw_os_error(errno)), ends, "{errno}");
        }
    }

    /// On HFS+ a library under `PIONEER` moves to `.PIONEER`, where a
    /// CDJ-3000 looks for it (issue #287); an empty `.PIONEER` is no
    /// obstacle, anything in it is.
    #[test]
    fn a_library_under_pioneer_moves_on_hfs_plus() {
        use volume::FileSystem::{Fat, HfsPlus, HfsPlusCaseSensitive};
        let device = std::env::temp_dir().join(format!("baken-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&device);
        std::fs::create_dir_all(device.join("PIONEER/rekordbox")).unwrap();
        std::fs::write(device.join("PIONEER/rekordbox/export.pdb"), b"x").unwrap();
        let root = |fs| library_root(&device, fs).map_err(|e| e.to_string());

        assert_eq!(root(Some(&Fat)), Ok((Root::Pioneer, false)));
        assert_eq!(root(None), Ok((Root::Pioneer, false)));
        assert_eq!(root(Some(&HfsPlus)), Ok((Root::Hidden, true)));
        assert_eq!(root(Some(&HfsPlusCaseSensitive)), Ok((Root::Hidden, true)));

        let hidden = device.join(".PIONEER");
        std::fs::create_dir(&hidden).unwrap();
        assert_eq!(root(Some(&HfsPlus)), Ok((Root::Hidden, true)));
        std::fs::write(hidden.join("gcred.dat"), b"x").unwrap();
        assert!(matches!(
            library_root(&device, Some(&HfsPlus)),
            Err(Error::HiddenFolderInTheWay(_))
        ));
        std::fs::remove_dir_all(&device).unwrap();
    }

    #[test]
    fn the_tally_counts_whole_units_and_what_it_overwrites() {
        let device = std::env::temp_dir().join(format!("baken-tally-{}", std::process::id()));
        std::fs::create_dir_all(device.join("Contents")).unwrap();
        std::fs::write(device.join("Contents/old.mp3"), [0u8; 5000]).unwrap();

        let mut t = Tally::new(&device, 4096, false);
        assert_eq!(t.total(), SPACE_MARGIN);
        t.file(1, None);
        t.file(0, None);
        assert_eq!(t.total(), SPACE_MARGIN + 4096);
        // 9000 bytes over 5000: three units for two
        let old = t.existing(&device.join("Contents/old.mp3"));
        assert_eq!(old, Some(5000));
        t.file(9000, old);
        assert_eq!(t.total(), SPACE_MARGIN + 2 * 4096);
        // two new directories, each counted once; nothing in them is looked up
        assert_eq!(t.existing(&device.join("Contents/A/B/new.mp3")), None);
        assert_eq!(t.existing(&device.join("Contents/A/B/other.mp3")), None);
        assert!(!t.dir(&device.join("Contents/A")));
        assert_eq!(t.total(), SPACE_MARGIN + 4 * 4096);

        // a `._` file of 4096 bytes takes a whole 32 KiB cluster
        let mut t = Tally::new(&device, 32 << 10, true);
        t.file(100, None);
        assert!(t.existing(&device.join("New/x.mp3")).is_none());
        assert_eq!(t.total(), SPACE_MARGIN + 4 * (32 << 10));

        // beside audio that stays, a file already there counts up to the
        // allowance only, a missing one in full (issue #465)
        let mut t = Tally::new(&device, 32 << 10, true);
        let there = device.join("Contents/old.mp3");
        t.beside_audio(&there, 40_000, true);
        assert_eq!(t.total(), SPACE_MARGIN + 2 * (32 << 10));
        for _ in 0..1000 {
            t.beside_audio(&there, 5000, true);
        }
        assert_eq!(t.total(), SPACE_MARGIN + REWRITE_ALLOWANCE);
        t.beside_audio(&device.join("Contents/new.DAT"), 5000, true);
        t.beside_audio(&there, 5000, false);
        assert_eq!(t.total(), SPACE_MARGIN + REWRITE_ALLOWANCE + 3 * (32 << 10));
        std::fs::remove_dir_all(&device).unwrap();
    }

    fn plan_track(track: collection::Track, usb_path: String, anlz: Option<Entry>) -> PlanTrack {
        PlanTrack {
            device: DeviceTrack {
                track,
                usb_path,
                ..self::track(FILE_TYPE_WAV, 16)
            },
            source: PathBuf::new(),
            anlz,
            stale_seek_table: false,
            source_offline: false,
        }
    }

    /// rekordbox's own analysis files of the fixture with the stick path and
    /// the XML's cues spliced in, as [`write_track`] writes them.
    #[test]
    fn copied_analysis_fits_its_estimate() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.claude/fixtures/JPHFAREKORD-20260918");
        let Ok(lib) = Library::load(&root.join("collection.xml")) else {
            return;
        };
        let Ok(index) = AnlzIndex::build(&[root.join("local-anlz")]) else {
            return;
        };
        let mut layout = layout::Layout::default();
        let mut checked = 0;
        for track in &lib.tracks {
            let Some(entry) = index.find(track) else {
                continue;
            };
            let usb_path = layout.assign(track);
            let pt = plan_track(track.clone(), usb_path.clone(), Some(entry.clone()));
            for kind in FileKind::ALL {
                let Some(mut file) = read_optional(&entry.sibling(kind.extension())).unwrap()
                else {
                    continue;
                };
                rewrite::prepare(&mut file, kind, &usb_path, &track.cues, track.grid_bpm());
                let len = file.to_bytes().len() as u64;
                let estimate = anlz_len(&pt, kind).unwrap();
                assert!(
                    len <= estimate,
                    "{} {kind:?}: {len} > {estimate}",
                    track.name
                );
                checked += 1;
            }
        }
        if checked > 0 {
            assert!(checked > 750, "{checked}");
        }
    }

    /// 20.5 s of a fast grid with every hot cue and some memory cues named at length.
    #[test]
    fn generated_analysis_fits_its_estimate() {
        let dir = std::env::temp_dir().join(format!("baken-generated-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("t.wav");
        let (rate, frames) = (44100u32, 44100u32 * 41 / 2);
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36 + frames * 4).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        for v in [16u32, 0x0002_0001, rate, rate * 4, 0x0010_0004] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(b"data");
        b.extend_from_slice(&(frames * 4).to_le_bytes());
        for i in 0..frames {
            let v = ((i as f32 * 0.05).sin() * 8000.0) as i16;
            b.extend_from_slice(&v.to_le_bytes());
            b.extend_from_slice(&v.to_le_bytes());
        }
        std::fs::write(&wav, b).unwrap();
        let audio = generate::measure(&wav).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        let cue = |num: i32, start: f64| collection::Cue {
            name: format!("a cue named at some length, number {num}"),
            start,
            num,
            ..Default::default()
        };
        let track = collection::Track {
            total_time: 20,
            tempos: vec![collection::Tempo {
                bpm: 300.0,
                metro: "4/4".into(),
                battito: 1,
                ..Default::default()
            }],
            cues: (0..8).chain([-1; 10]).map(|n| cue(n, 1.0)).collect(),
            ..Default::default()
        };
        let usb_path = "/Contents/Some Artist/Some Album/a long file name for the track.wav";
        let pt = plan_track(track.clone(), usb_path.into(), None);
        let files = generate::build_files(&track, usb_path, &audio, None);
        for (kind, file) in FileKind::ALL.into_iter().zip(files) {
            let len = file.to_bytes().len() as u64;
            let estimate = anlz_len(&pt, kind).unwrap();
            assert!(len <= estimate, "{kind:?}: {len} > {estimate}");
        }
    }

    #[test]
    fn a_temp_file_goes_with_its_handle() {
        let tmp = TempFile::new("mp3");
        std::fs::write(&tmp.0, b"x").unwrap();
        let path = tmp.0.clone();
        assert!(path.is_file());
        drop(tmp);
        assert!(!path.exists());
        assert_ne!(TempFile::new("mp3").0, TempFile::new("mp3").0);
    }

    /// `--cdjsafe` builds a generated track without `PVBR` frames and sets them
    /// once the transcoded file is on the stick; that must equal building with them.
    #[test]
    fn cdjsafe_pvbr_set_late_equals_pvbr_built_with_frames() {
        let mut late = AnlzFile {
            header_tail: [0; 16],
            sections: vec![generate::assemble::pvbr(None)],
        };
        let mp3 = Mp3Audio {
            frames: 19698,
            seek: Some(vec![7; 400].into()),
            ..Default::default()
        };
        rewrite::set_pvbr(&mut late, &mp3);
        assert_eq!(
            late.sections[0].bytes,
            generate::assemble::pvbr(Some(&mp3)).bytes
        );
    }

    #[test]
    fn ahead_hands_out_every_index_once_within_the_window() {
        let ahead = Ahead::new(20);
        let mut got = Vec::new();
        while got.len() < ahead.window {
            got.push(ahead.take().unwrap());
        }
        ahead.written(3);
        for _ in 0..3 {
            got.push(ahead.take().unwrap());
        }
        ahead.written(20);
        while let Some(i) = ahead.take() {
            got.push(i);
        }
        assert_eq!(got, (0..20).collect::<Vec<_>>());
        let stopped = Ahead::new(5);
        stopped.stop();
        assert_eq!(stopped.take(), None);
    }

    #[test]
    fn measured_values_fill_only_what_the_xml_left_at_zero() {
        let wav = with_measured(&track(FILE_TYPE_WAV, 24), &audio(), None);
        assert_eq!(
            (wav.sample_rate, wav.bitrate, wav.track.total_time),
            (44100, 2116, 200)
        );
        let flac = with_measured(&track(FILE_TYPE_FLAC, 16), &audio(), None);
        assert_eq!(flac.bitrate, 1411);

        let mp3 = Mp3Audio {
            frames: 7656,
            bytes: 7656 * 1045,
            sample_rate: 44100,
            ..Default::default()
        };
        assert_eq!(
            with_measured(&track(FILE_TYPE_MP3, 16), &audio(), Some(mp3.clone())).bitrate,
            320
        );
        // 8 MB over 200.5 s
        assert_eq!(
            with_measured(&track(FILE_TYPE_M4A, 16), &audio(), None).bitrate,
            319
        );

        let mut from_xml = track(FILE_TYPE_MP3, 16);
        from_xml.sample_rate = 48000;
        from_xml.bitrate = 256;
        from_xml.track.total_time = 199;
        let kept = with_measured(&from_xml, &audio(), Some(mp3));
        assert_eq!(
            (kept.sample_rate, kept.bitrate, kept.track.total_time),
            (48000, 256, 199)
        );

        let silent = with_measured(&track(FILE_TYPE_FLAC, 16), &Measured::default(), None);
        assert_eq!((silent.sample_rate, silent.bitrate), (0, 0));
    }
}
