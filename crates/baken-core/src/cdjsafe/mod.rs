//! CDJ-safe MP3 transcode of rekordbox playlists (`baken cdjsafe`).
//!
//! Two phases: [`plan`] reads the XML and validates sources without touching
//! any file; [`convert`] transcodes and writes the new XML. [`check::check`]
//! takes the same plan and only reports what each class of player does with
//! every track.

pub mod check;
mod header;
mod id3;
mod lame;
mod location;
mod matrix;
mod resample;
mod source;
mod spectrum;
mod tags;
mod transcode;
mod xml;

pub use header::{header_frame, lead_samples, HeaderFrame};
pub(crate) use header::{match_header_frame, WAVE_FORMAT_EXTENSIBLE};
pub use lame::{lame_version, set_libmp3lame};
pub use location::{decode_location, encode_location, sanitize_filename, stick_path};
pub(crate) use source::unrecognised;
pub use source::{probe, SourceInfo};
pub use transcode::{check_encoder, shift_for, shift_of, transcode, Transcoded};
pub use xml::CDJSAFE_FOLDER_NAME;

use anyhow::Context;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::fsname::write_atomic;
use crate::headroom::DecodeErrors;
use crate::rbsort::{find_playlists, split_playlist_path};
use crate::{CancelToken, Error, Progress, Result};

use xml::{NewPlaylist, NewTrack, SourceTrack};

/// Appended to the name of every playlist [`convert`] writes, so importing it
/// into rekordbox never collides with the original playlist.
const OUTPUT_SUFFIX: &str = "-CDJ-safe";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Source already 320 kbps CBR MP3 @ 44.1 kHz — byte-identical copy.
    Copy,
    /// Re-encode from a lossless source.
    Reencode,
    /// Re-encode from a lossy source (generation loss, surfaced in the report).
    ReencodeLossy,
}

/// Why a playlist entry is left out of the conversion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    /// The decoded path is not a file on disk.
    NotFound,
    /// `Location` is not a `file://` URL or has a bad percent-escape; the
    /// message says which. [`SkippedTrack::location`] holds the raw value.
    BadLocation(String),
}

/// A playlist entry whose source cannot be reached: the file is not on disk,
/// or its `Location` cannot be decoded into a path. Skipped rather than
/// fatal: this is the emergency stick, so everything that exists still gets
/// written, and one hand-edited row does not stop a 300-track conversion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedTrack {
    pub name: String,
    pub track_id: String,
    pub location: String,
    pub reason: SkipReason,
}

/// Validated playlists ready to convert. Nothing on disk has been touched yet.
#[derive(Debug)]
pub struct Plan {
    xml_path: PathBuf,
    xml_data: Vec<u8>,
    playlists: Vec<Selected>,
    /// Every reachable track once, in the order the playlists first list it.
    sources: Vec<SourceTrack>,
    skipped: Vec<SkippedTrack>,
    max_track_id: u64,
}

/// One playlist of a [`Plan`]: its path under ROOT and its reachable tracks
/// as indices into `Plan::sources`, in playlist order.
#[derive(Debug)]
struct Selected {
    path: Vec<String>,
    sources: Vec<usize>,
}

impl Plan {
    /// Number of tracks to convert; a track in several playlists counts once.
    pub fn len(&self) -> usize {
        self.sources.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    /// Paths (`Folder/Name`) of the playlists the plan covers.
    pub fn playlists(&self) -> Vec<String> {
        self.playlists.iter().map(|p| p.path.join("/")).collect()
    }

    /// Playlist entries whose sources cannot be reached; they are left out of
    /// the conversion and of the new playlist.
    pub fn skipped(&self) -> &[SkippedTrack] {
        &self.skipped
    }

    /// Track names in plan order.
    pub fn track_names(&self) -> impl Iterator<Item = &str> {
        self.sources.iter().map(|s| s.name.as_str())
    }

    /// Tracks whose `<TRACK>` lacks `TotalTime`; rekordbox silently skips
    /// cue import for those.
    pub fn missing_total_time(&self) -> Vec<&str> {
        self.sources
            .iter()
            .filter(|s| !s.has_total_time)
            .map(|s| s.name.as_str())
            .collect()
    }
}

/// What [`convert`] did, per track in plan order.
#[derive(Debug)]
pub struct Report {
    pub tracks: Vec<(String, Action)>,
    pub output_xml: PathBuf,
    /// Name of the playlist written to the XML (`<source>-CDJ-safe`); the
    /// first one when there are several.
    pub playlist_name: String,
    /// Every playlist written to the XML, as its path there:
    /// `CDJ-safe (MP3)/Sets/Friday-CDJ-safe`.
    pub playlists: Vec<String>,
    /// Names of tracks skipped because their sources could not be reached
    /// (see [`Plan::skipped`]).
    pub skipped: Vec<String>,
    /// Tracks with packets that did not decode, by name: the MP3 is silent
    /// there (issue #467).
    pub damaged: Vec<(String, DecodeErrors)>,
}

impl Report {
    pub fn count(&self, action: Action) -> usize {
        self.tracks.iter().filter(|(_, a)| *a == action).count()
    }
}

/// Read `xml`, locate `playlist` (`Folder/Name`), and check which sources can
/// be reached. A file that is not on disk, or a `Location` that cannot be
/// decoded into a path, is recorded in [`Plan::skipped`] with its reason and
/// left out; only a playlist with nothing reachable at all is an error.
pub fn plan(xml: &Path, playlist: &str) -> Result<Plan> {
    plan_playlists(xml, &[playlist.to_string()])
}

/// [`plan`] for several playlists, each track once however many of them hold
/// it. Empty `playlists` means every TrackID-referenced playlist except the
/// ones an earlier conversion wrote (under the `CDJ-safe (MP3)` folder, or
/// named `…-CDJ-safe`). Playlists without tracks are left out.
pub fn plan_playlists(xml: &Path, playlists: &[String]) -> Result<Plan> {
    let mut targets: Vec<Vec<String>> = Vec::new();
    for playlist in playlists {
        let path = split_playlist_path(playlist);
        if path.is_empty() {
            return Err(Error::EmptyPlaylistPath);
        }
        if !targets.contains(&path) {
            targets.push(path);
        }
    }

    let xml_data = fs::read(xml).with_context(|| format!("Failed to read {}", xml.display()))?;

    let (mut found, max_track_id) = find_playlists(&xml_data, &targets)?;
    found.retain(|p| !p.track_ids.is_empty() && !(targets.is_empty() && written_here(&p.path)));
    if found.is_empty() {
        return Err(match targets.as_slice() {
            [one] => Error::EmptyPlaylist(one.join("/")),
            _ => Error::NoSortablePlaylists,
        });
    }

    let mut seen = HashSet::new();
    let track_ids: Vec<String> = found
        .iter()
        .flat_map(|p| &p.track_ids)
        .filter(|id| seen.insert(id.as_str()))
        .cloned()
        .collect();

    let mut index = HashMap::new();
    let mut sources = Vec::with_capacity(track_ids.len());
    let mut skipped = Vec::new();
    for src in xml::collect_tracks(&xml_data, &track_ids)? {
        let reason = match &src.location_error {
            Some(why) => Some(SkipReason::BadLocation(why.clone())),
            None if !Path::new(&src.location).is_file() => Some(SkipReason::NotFound),
            None => None,
        };
        match reason {
            Some(reason) => skipped.push(SkippedTrack {
                name: src.name,
                track_id: src.id,
                location: src.location,
                reason,
            }),
            None => {
                index.insert(src.id.clone(), sources.len());
                sources.push(src);
            }
        }
    }
    if sources.is_empty() {
        let count = skipped.len();
        return Err(match found.as_slice() {
            [one] => Error::AllSourcesMissing {
                playlist: one.path.join("/"),
                count,
            },
            _ => Error::NoSourcesFound {
                playlists: found.len(),
                count,
            },
        });
    }

    let playlists = found
        .into_iter()
        .map(|p| Selected {
            sources: p
                .track_ids
                .iter()
                .filter_map(|id| index.get(id).copied())
                .collect(),
            path: p.path,
        })
        .collect();

    Ok(Plan {
        xml_path: xml.to_path_buf(),
        xml_data,
        playlists,
        sources,
        skipped,
        max_track_id,
    })
}

/// A playlist an earlier [`convert`] wrote, imported back into rekordbox.
fn written_here(path: &[String]) -> bool {
    path.first().is_some_and(|p| p == CDJSAFE_FOLDER_NAME)
        || path.last().is_some_and(|p| p.ends_with(OUTPUT_SUFFIX))
}

/// Transcode every present track in `plan` into `out_dir` (created if
/// missing) and write the updated XML to `output_xml`, or next to the input as
/// `<stem>-out.xml`. Each playlist is written as `<playlist>-CDJ-safe` in its
/// own folders under `CDJ-safe (MP3)`; a playlist none of whose tracks could
/// be reached is left out. Any conversion failure or cancellation aborts
/// before the XML is written; a partial USB defeats the purpose. So does a collection XML that changed
/// since [`plan`] read it: that returns [`Error::XmlChanged`] with the MP3s
/// left in place, and a fresh plan picks them up as plain copies. The XML is
/// written to a sibling temp file and renamed into place, so an interrupted
/// run never leaves a truncated file at `output_xml`.
pub fn convert(
    plan: &Plan,
    out_dir: &Path,
    output_xml: Option<&Path>,
    progress: &dyn Progress,
    cancel: &CancelToken,
) -> Result<Report> {
    fs::create_dir_all(out_dir)
        .with_context(|| format!("Failed to create {}", out_dir.display()))?;
    let out_dir = out_dir
        .canonicalize()
        .context("Failed to resolve output directory")?;

    let dest_paths = plan_filenames(&plan.sources, &out_dir);
    let total = plan.sources.len();
    let done = AtomicUsize::new(0);

    let results: Vec<Option<anyhow::Result<(Action, Transcoded)>>> = plan
        .sources
        .par_iter()
        .zip(&dest_paths)
        .map(|(src, dst)| {
            if cancel.is_cancelled() {
                return None;
            }
            let result = process_track(src, dst);
            progress.on_file_done(done.fetch_add(1, Ordering::Relaxed) + 1, total, dst);
            Some(result)
        })
        .collect();

    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }

    let mut actions = Vec::with_capacity(total);
    let mut shifts = Vec::with_capacity(total);
    let mut damaged = Vec::new();
    let mut failures = Vec::new();
    for (src, result) in plan.sources.iter().zip(results.into_iter().flatten()) {
        match result {
            Ok((action, made)) => {
                actions.push(action);
                shifts.push(made.shift);
                damaged.extend(made.errors.map(|e| (src.name.clone(), e)));
            }
            Err(e) => failures.push(format!("{}: {:#}", src.name, e)),
        }
    }
    if !failures.is_empty() {
        return Err(Error::ConversionFailed { failures, total });
    }
    ensure_xml_unchanged(plan)?;

    // An XML an earlier run wrote: its tracks at these files and its folder
    // are brought up to date instead of written a second time (issue #332).
    let earlier = xml::earlier(&plan.xml_data)?;
    let new_tracks = build_new_tracks(&dest_paths, &shifts, plan.max_track_id, &earlier.track_ids)?;
    let replaced: HashSet<u64> = new_tracks
        .iter()
        .map(|t| t.track_id)
        .filter(|id| *id <= plan.max_track_id)
        .collect();
    let new_playlists: Vec<NewPlaylist> = plan
        .playlists
        .iter()
        .filter(|p| !p.sources.is_empty())
        .map(|p| {
            let mut path = p.path.clone();
            if let Some(name) = path.last_mut() {
                name.push_str(OUTPUT_SUFFIX);
            }
            NewPlaylist {
                path,
                track_ids: p
                    .sources
                    .iter()
                    .map(|&i| new_tracks[i].track_id.to_string())
                    .collect(),
            }
        })
        .collect();

    let output = match output_xml {
        Some(p) => p.to_path_buf(),
        None => default_output_path(&plan.xml_path)?,
    };
    let mut written: Vec<NewPlaylist> = earlier
        .playlists
        .into_iter()
        .filter(|old| new_playlists.iter().all(|new| new.path != old.path))
        .collect();
    written.extend(new_playlists.iter().cloned());
    let output_bytes = xml::rewrite_xml(
        &plan.xml_data,
        &plan.sources,
        &new_tracks,
        &written,
        &replaced,
        earlier.folders,
    )?;
    write_atomic(&output, &output_bytes)
        .with_context(|| format!("Failed to write {}", output.display()))?;

    Ok(Report {
        tracks: plan
            .sources
            .iter()
            .map(|s| s.name.clone())
            .zip(actions)
            .collect(),
        output_xml: output,
        playlist_name: new_playlists[0].path.last().cloned().unwrap_or_default(),
        playlists: new_playlists
            .iter()
            .map(|p| format!("{CDJSAFE_FOLDER_NAME}/{}", p.path.join("/")))
            .collect(),
        skipped: plan.skipped.iter().map(|s| s.name.clone()).collect(),
        damaged,
    })
}

/// The plan holds a snapshot of the XML taken at [`plan`] time, and the
/// conversion can run for minutes. If rekordbox exported a new collection in
/// between, rewriting from the snapshot would silently overwrite it.
fn ensure_xml_unchanged(plan: &Plan) -> Result<()> {
    let current = fs::read(&plan.xml_path)
        .with_context(|| format!("Failed to re-read {}", plan.xml_path.display()))?;
    if current == plan.xml_data {
        Ok(())
    } else {
        Err(Error::XmlChanged {
            path: plan.xml_path.clone(),
        })
    }
}

/// Assign collision-free output filenames: source stem, FAT32-sanitized,
/// lowercase `.mp3` extension, numeric suffix on collision. A source that
/// lives in `out_dir` keeps its name to itself, so no output, its own
/// included, is ever written over a source (issue #314).
fn plan_filenames(sources: &[SourceTrack], out_dir: &Path) -> Vec<PathBuf> {
    // Case-insensitive, like FAT32 and exFAT, and blind to the Unicode form:
    // macOS stores both forms of a name as one file (issue #325).
    let key = |name: &str| crate::fsname::nfc_str(name).to_lowercase();
    let mut taken: HashSet<String> = sources
        .iter()
        .map(|src| Path::new(&src.location))
        .filter(|src| {
            src.parent()
                .and_then(|dir| dir.canonicalize().ok())
                .is_some_and(|dir| dir == out_dir)
        })
        .filter_map(|src| Some(key(src.file_name()?.to_str()?)))
        .collect();
    sources
        .iter()
        .map(|src| {
            let stem = Path::new(&src.location)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| src.name.clone());
            let stem = sanitize_filename(&stem);
            let mut filename = format!("{}.mp3", stem);
            let mut n = 1;
            while !taken.insert(key(&filename)) {
                n += 1;
                filename = format!("{} ({}).mp3", stem, n);
            }
            out_dir.join(filename)
        })
        .collect()
}

/// What was done with the track, and the MP3 made of it: by how many seconds
/// its cues and grid have to move to stay on the audio (0 for a copy), and
/// what of the source did not decode.
fn process_track(src: &SourceTrack, dst: &Path) -> anyhow::Result<(Action, Transcoded)> {
    let src_path = Path::new(&src.location);
    // The XML keeps `dst` as planned; only the file on disk takes the native name.
    let dst = &crate::fsname::native(dst);
    // Reached through a link, say. Copying a file onto itself empties it, and
    // a failed transcode removes its output.
    if let (Ok(a), Ok(b)) = (src_path.canonicalize(), dst.canonicalize()) {
        anyhow::ensure!(a != b, "the output {} is the source itself", dst.display());
    }
    let info: SourceInfo = source::probe(src_path)?;

    if info.is_compatible_mp3() {
        fs::copy(src_path, dst).context("Failed to copy")?;
        let copy = Transcoded {
            shift: 0.0,
            errors: None,
        };
        Ok((Action::Copy, copy))
    } else {
        let made = transcode::transcode(src_path, dst)?;
        let action = if info.is_lossy() {
            Action::ReencodeLossy
        } else {
            Action::Reencode
        };
        Ok((action, made))
    }
}

/// A file the collection already lists keeps that track's TrackID, so the
/// playlists that hold it go on pointing at it; the others are numbered on
/// from the largest TrackID.
fn build_new_tracks(
    dest_paths: &[PathBuf],
    shifts: &[f64],
    max_track_id: u64,
    listed: &HashMap<String, u64>,
) -> anyhow::Result<Vec<NewTrack>> {
    let mut next = max_track_id;
    dest_paths
        .iter()
        .zip(shifts)
        .map(|(dst, &shift)| {
            let size = fs::metadata(dst)
                .with_context(|| format!("Missing output file {}", dst.display()))?
                .len();
            let track_id = match listed.get(&crate::fsname::nfc_str(&dst.to_string_lossy())) {
                Some(id) => *id,
                None => {
                    next = next
                        .checked_add(1)
                        .context("The collection's TrackIDs leave no room for new ones")?;
                    next
                }
            };
            Ok(NewTrack {
                track_id,
                location_url: encode_location(dst),
                size,
                shift,
            })
        })
        .collect()
}

/// Default output XML path: same directory as input, `-out` appended to the
/// stem, extension preserved. `/a/b/c.xml` -> `/a/b/c-out.xml`.
pub fn default_output_path(input: &Path) -> Result<PathBuf> {
    let stem = input
        .file_stem()
        .ok_or_else(|| Error::InvalidXmlPath(input.to_path_buf()))?;
    let mut name = OsString::from(stem);
    name.push("-out");
    if let Some(ext) = input.extension() {
        name.push(".");
        name.push(ext);
    }
    Ok(input.with_file_name(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_output_appends_out_to_stem() {
        let p = default_output_path(Path::new("/a/b/c.xml")).unwrap();
        assert_eq!(p, PathBuf::from("/a/b/c-out.xml"));
    }

    #[test]
    fn default_output_for_bare_filename() {
        let p = default_output_path(Path::new("coll.xml")).unwrap();
        assert_eq!(p, PathBuf::from("coll-out.xml"));
    }

    #[test]
    fn default_output_without_extension() {
        let p = default_output_path(Path::new("/a/b/c")).unwrap();
        assert_eq!(p, PathBuf::from("/a/b/c-out"));
    }

    fn src(location: &str) -> SourceTrack {
        SourceTrack::test_stub(location)
    }

    fn write_collection(dir: &Path, locations: &[(&str, &str)]) -> PathBuf {
        let urls: Vec<(&str, String)> = locations
            .iter()
            .map(|(name, path)| (*name, format!("file://localhost{path}")))
            .collect();
        write_collection_raw(dir, &urls)
    }

    /// Like `write_collection`, but `Location` values are written verbatim.
    fn write_collection_raw(dir: &Path, locations: &[(&str, String)]) -> PathBuf {
        let mut tracks = String::new();
        let mut keys = String::new();
        for (i, (name, location)) in locations.iter().enumerate() {
            tracks.push_str(&format!(
                r#"<TRACK TrackID="{id}" Name="{name}" TotalTime="100" Location="{location}"/>"#,
                id = i + 1
            ));
            keys.push_str(&format!(r#"<TRACK Key="{}"/>"#, i + 1));
        }
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><DJ_PLAYLISTS Version="1.0.0"><COLLECTION Entries="{n}">{tracks}</COLLECTION><PLAYLISTS><NODE Type="0" Name="ROOT" Count="2"><NODE Name="Set" Type="1" KeyType="0" Entries="{n}">{keys}</NODE><NODE Name="Empty" Type="1" KeyType="0" Entries="0"/></NODE></PLAYLISTS></DJ_PLAYLISTS>"#,
            n = locations.len()
        );
        let path = dir.join("collection.xml");
        fs::write(&path, xml).unwrap();
        path
    }

    #[test]
    fn plan_skips_missing_files_and_renames_output_playlist() {
        let dir = std::env::temp_dir().join(format!("baken-plan-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let present = dir.join("present.wav");
        fs::write(&present, b"").unwrap();
        let xml = write_collection(
            &dir,
            &[
                ("Present", present.to_str().unwrap()),
                ("Gone", dir.join("gone.wav").to_str().unwrap()),
            ],
        );

        let plan = plan(&xml, "Set").unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan.skipped().len(), 1);
        assert_eq!(plan.skipped()[0].name, "Gone");
        assert_eq!(plan.skipped()[0].reason, SkipReason::NotFound);
        assert_eq!(plan.playlists(), ["Set"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_skips_an_undecodable_location_like_a_missing_file() {
        let dir = std::env::temp_dir().join(format!("baken-plan-badloc-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let present = dir.join("present.wav");
        fs::write(&present, b"").unwrap();
        let xml = write_collection_raw(
            &dir,
            &[
                ("Present", format!("file://localhost{}", present.display())),
                ("Hand-edited", r"C:\Music\track.mp3".to_string()),
                ("Bad escape", "file://localhost/Music/%ZZ.mp3".to_string()),
            ],
        );

        let plan = plan(&xml, "Set").unwrap();
        assert_eq!(plan.len(), 1);
        let skipped = plan.skipped();
        assert_eq!(skipped.len(), 2);
        assert_eq!(skipped[0].name, "Hand-edited");
        assert_eq!(skipped[0].location, r"C:\Music\track.mp3");
        assert!(matches!(skipped[0].reason, SkipReason::BadLocation(_)));
        assert!(matches!(skipped[1].reason, SkipReason::BadLocation(_)));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_reports_a_self_closing_playlist_as_empty() {
        let dir = std::env::temp_dir().join(format!("baken-plan-empty-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let xml = write_collection(&dir, &[("Present", "/nowhere.wav")]);

        let err = plan(&xml, "Empty").unwrap_err();
        assert!(
            matches!(err, Error::EmptyPlaylist(ref p) if p == "Empty"),
            "{err}"
        );
        let err = plan(&xml, "Nope").unwrap_err();
        assert!(
            matches!(err, Error::PlaylistNotFound(ref p) if p == "Nope"),
            "{err}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn convert_refuses_an_xml_that_changed_since_the_plan() {
        let dir = std::env::temp_dir().join(format!("baken-plan-changed-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let present = dir.join("present.wav");
        fs::write(&present, b"").unwrap();
        let xml = write_collection(&dir, &[("Present", present.to_str().unwrap())]);

        let plan = plan(&xml, "Set").unwrap();
        assert!(ensure_xml_unchanged(&plan).is_ok());

        // rekordbox re-exports the collection while the transcodes run.
        write_collection(&dir, &[("Renamed", present.to_str().unwrap())]);
        let err = ensure_xml_unchanged(&plan).unwrap_err();
        assert!(
            matches!(err, Error::XmlChanged { ref path } if *path == xml),
            "{err}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_fails_when_every_file_is_missing() {
        let dir = std::env::temp_dir().join(format!("baken-plan-none-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let xml = write_collection(&dir, &[("Gone", dir.join("gone.wav").to_str().unwrap())]);

        let err = plan(&xml, "Set").unwrap_err();
        assert!(
            matches!(err, Error::AllSourcesMissing { count: 1, .. }),
            "{err}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Tracks 1, 2 and 4 are on disk, 3 is not; 4 is an earlier conversion.
    fn write_library(dir: &Path) -> PathBuf {
        for name in ["a.wav", "b.wav", "c.mp3"] {
            fs::write(dir.join(name), b"").unwrap();
        }
        let track = |id: u32, file: &str| {
            format!(
                r#"<TRACK TrackID="{id}" Name="T{id}" TotalTime="100" Location="file://localhost{}"/>"#,
                dir.join(file).display()
            )
        };
        let playlist = |name: &str, ids: &[u32]| {
            let keys: String = ids
                .iter()
                .map(|id| format!(r#"<TRACK Key="{id}"/>"#))
                .collect();
            format!(
                r#"<NODE Name="{name}" Type="1" KeyType="0" Entries="{}">{keys}</NODE>"#,
                ids.len()
            )
        };
        let xml = [
            r#"<?xml version="1.0" encoding="UTF-8"?><DJ_PLAYLISTS Version="1.0.0"><COLLECTION Entries="4">"#.to_string(),
            track(1, "a.wav"),
            track(2, "b.wav"),
            track(3, "gone.wav"),
            track(4, "c.mp3"),
            r#"</COLLECTION><PLAYLISTS><NODE Type="0" Name="ROOT" Count="6"><NODE Type="0" Name="Sets" Count="2">"#.into(),
            playlist("Friday", &[1, 2, 1]),
            playlist("Saturday", &[2, 3]),
            "</NODE>".into(),
            playlist("Gone", &[3]),
            playlist("Gone too", &[3]),
            r#"<NODE Name="Empty" Type="1" KeyType="0" Entries="0"/><NODE Type="0" Name="CDJ-safe (MP3)" Count="1">"#.into(),
            playlist("Friday-CDJ-safe", &[4]),
            "</NODE>".into(),
            playlist("Old-CDJ-safe", &[4]),
            "</NODE></PLAYLISTS></DJ_PLAYLISTS>".into(),
        ]
        .concat();
        let path = dir.join("collection.xml");
        fs::write(&path, xml).unwrap();
        path
    }

    #[test]
    fn every_playlist_takes_each_track_once_and_leaves_earlier_output_out() {
        let dir = std::env::temp_dir().join(format!("baken-plan-all-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let xml = write_library(&dir);

        let plan = plan_playlists(&xml, &[]).unwrap();
        assert_eq!(
            plan.playlists(),
            ["Sets/Friday", "Sets/Saturday", "Gone", "Gone too"]
        );
        assert_eq!(plan.track_names().collect::<Vec<_>>(), ["T1", "T2"]);
        assert_eq!(plan.skipped().len(), 1);
        assert_eq!(plan.skipped()[0].name, "T3");
        let sources: Vec<&[usize]> = plan.playlists.iter().map(|p| &p.sources[..]).collect();
        assert_eq!(sources, [&[0, 1, 0][..], &[1], &[], &[]]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn named_playlists_are_taken_once_each_even_from_earlier_output() {
        let dir = std::env::temp_dir().join(format!("baken-plan-named-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let xml = write_library(&dir);

        let names = [
            "CDJ-safe (MP3)/Friday-CDJ-safe",
            "Sets/Friday",
            " Sets / Friday ",
        ];
        let plan = plan_playlists(&xml, &names.map(String::from)).unwrap();
        assert_eq!(
            plan.playlists(),
            ["CDJ-safe (MP3)/Friday-CDJ-safe", "Sets/Friday"]
        );
        assert_eq!(plan.len(), 3);

        let err = plan_playlists(&xml, &["Gone".into(), "Gone too".into()]).unwrap_err();
        assert!(
            matches!(
                err,
                Error::NoSourcesFound {
                    playlists: 2,
                    count: 1
                }
            ),
            "{err}"
        );
        let err = plan_playlists(&xml, &["Gone".into(), "Empty".into()]).unwrap_err();
        assert!(
            matches!(err, Error::AllSourcesMissing { ref playlist, count: 1 } if playlist == "Gone"),
            "{err}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn filenames_are_sanitized_lowercase_mp3_and_collision_free() {
        let sources = vec![
            src("/m/Track One.FLAC"),
            src("/m/other/Track One.wav"),
            src("/m/bad:name?.aiff"),
        ];
        let out = plan_filenames(&sources, Path::new("/out"));
        assert_eq!(out[0], PathBuf::from("/out/Track One.mp3"));
        assert_eq!(out[1], PathBuf::from("/out/Track One (2).mp3"));
        assert_eq!(out[2], PathBuf::from("/out/bad_name_.mp3"));
    }

    #[test]
    fn two_unicode_forms_of_one_name_do_not_share_an_output() {
        let sources = vec![src("/a/caf\u{e9}.wav"), src("/b/cafe\u{301}.wav")];
        let out = plan_filenames(&sources, Path::new("/out"));
        assert_eq!(out[0], PathBuf::from("/out/caf\u{e9}.mp3"));
        assert_eq!(out[1], PathBuf::from("/out/cafe\u{301} (2).mp3"));
    }

    #[test]
    fn no_output_takes_the_name_of_a_source_in_the_output_folder() {
        let dir = std::env::temp_dir().join(format!("baken-outdir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("elsewhere")).unwrap();
        let dir = dir.canonicalize().unwrap();
        let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
        let sources = vec![
            src(&path("elsewhere/Song.wav")),
            src(&path("song.mp3")),
            src(&path("low.MP3")),
        ];

        let out = plan_filenames(&sources, &dir);
        assert_eq!(out[0], dir.join("Song (2).mp3"));
        assert_eq!(out[1], dir.join("song (3).mp3"));
        assert_eq!(out[2], dir.join("low (2).mp3"));

        let _ = fs::remove_dir_all(&dir);
    }
}
