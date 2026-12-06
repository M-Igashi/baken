//! `collection.xml` (rekordbox "Export Collection in xml format") to a typed model.

use anyhow::{Context, Result};
use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct Tempo {
    pub inizio: f64,
    pub bpm: f64,
    pub metro: String,
    pub battito: u32,
}

#[derive(Debug, Clone, Default)]
pub struct Cue {
    pub name: String,
    /// rekordbox `Type`: 0 cue, 1 fade-in, 2 fade-out, 3 load, 4 loop.
    pub kind: u32,
    pub start: f64,
    pub end: Option<f64>,
    /// -1 memory cue, 0..=15 hot cue A..P.
    pub num: i32,
    pub rgb: Option<(u8, u8, u8)>,
    /// `Name` started with [`ACTIVE_LOOP_MARKER`], which is not kept in `name`.
    pub marked: bool,
    /// The colour a marker at the start of `Name` gives a memory cue or loop,
    /// 1 to 8 as in [`MEMORY_CUE_COLOURS`]; the marker is not kept in `name`.
    pub colour: Option<u8>,
}

impl Cue {
    pub fn is_hot(&self) -> bool {
        self.num >= 0
    }
    pub fn is_loop(&self) -> bool {
        self.kind == 4 || self.end.is_some()
    }
    pub fn is_memory_loop(&self) -> bool {
        !self.is_hot() && self.is_loop()
    }
}

/// The XML has no field for an active loop (a memory loop the player engages
/// when playback reaches it), so a memory loop whose `Name` starts with this,
/// in any case, is one (issue #210).
pub const ACTIVE_LOOP_MARKER: &str = "[active]";

/// rekordbox's XML gives a memory cue or loop no colour (issue #379), so one
/// whose `Name` starts with one of these in brackets, in any case, as in
/// `[red] Drop`, gets it. They are the names of rekordbox's eight colours;
/// the stick stores the position in this list, counted from 1.
pub const MEMORY_CUE_COLOURS: [&str; 8] = [
    "pink", "red", "orange", "yellow", "green", "aqua", "blue", "purple",
];

/// The markers a cue name starts with, in any order: the name without them,
/// whether [`ACTIVE_LOOP_MARKER`] was one, and the colour.
fn split_markers(name: String) -> (String, bool, Option<u8>) {
    let active = ACTIVE_LOOP_MARKER.trim_matches(['[', ']']);
    let (mut rest, mut marked, mut colour) = (name.as_str(), false, None);
    while let Some((word, tail)) = rest
        .trim_start()
        .strip_prefix('[')
        .and_then(|t| t.split_once(']'))
    {
        let named = MEMORY_CUE_COLOURS
            .iter()
            .position(|c| c.eq_ignore_ascii_case(word));
        match named {
            _ if !marked && word.eq_ignore_ascii_case(active) => marked = true,
            Some(i) if colour.is_none() => colour = Some(i as u8 + 1),
            _ => break,
        }
        rest = tail;
    }
    if marked || colour.is_some() {
        (rest.trim_start().to_string(), marked, colour)
    } else {
        (name, false, None)
    }
}

/// The track's active loop: players take one, so the earliest marked memory loop.
pub fn active_loop(cues: &[Cue]) -> Option<&Cue> {
    cues.iter()
        .filter(|c| c.marked && c.is_memory_loop())
        .min_by(|a, b| a.start.total_cmp(&b.start))
}

/// A track whose [`ACTIVE_LOOP_MARKER`]s do not name exactly one memory loop.
#[derive(Debug, Clone, PartialEq)]
pub enum ActiveLoopWarning {
    /// Several memory loops are marked; only the one at `used` seconds is active.
    Several {
        track: String,
        count: usize,
        used: f64,
    },
    /// Only cues that are not memory loops are marked, so none is active.
    NotAMemoryLoop { track: String },
}

impl ActiveLoopWarning {
    pub fn check(track: &Track) -> Option<Self> {
        let count = track
            .cues
            .iter()
            .filter(|c| c.marked && c.is_memory_loop())
            .count();
        match active_loop(&track.cues) {
            Some(used) if count > 1 => Some(Self::Several {
                track: track.name.clone(),
                count,
                used: used.start,
            }),
            None if track.cues.iter().any(|c| c.marked) => Some(Self::NotAMemoryLoop {
                track: track.name.clone(),
            }),
            _ => None,
        }
    }
}

impl std::fmt::Display for ActiveLoopWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Several { track, count, used } => write!(
                f,
                "{track}: {count} memory loops are named {ACTIVE_LOOP_MARKER}, but a player takes one active loop per track; only the one at {used:.3} s is written as active"
            ),
            Self::NotAMemoryLoop { track } => write!(
                f,
                "{track}: {ACTIVE_LOOP_MARKER} is on a cue that is not a memory loop, so the track gets no active loop"
            ),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Track {
    pub id: u64,
    pub name: String,
    pub artist: String,
    pub composer: String,
    pub album: String,
    pub grouping: String,
    pub genre: String,
    pub kind: String,
    pub size: u64,
    pub total_time: u32,
    pub disc_number: u32,
    pub track_number: u32,
    pub year: u32,
    pub average_bpm: f64,
    pub date_added: String,
    pub bit_rate: u32,
    pub sample_rate: u32,
    pub comments: String,
    pub play_count: u32,
    /// 0, 51, 102, 153, 204, 255 for 0..=5 stars.
    pub rating: u32,
    /// Decoded filesystem path.
    pub location: String,
    pub remixer: String,
    pub tonality: String,
    pub label: String,
    pub mix: String,
    /// `0xRRGGBB`.
    pub colour: Option<u32>,
    pub tempos: Vec<Tempo>,
    pub cues: Vec<Cue>,
}

impl Track {
    /// The track with every beat grid and cue time `seconds` later: what a
    /// `--cdjsafe` MP3 needs, which plays that much later than the source
    /// these times are of (issue #374).
    pub fn delayed(&self, seconds: f64) -> Track {
        let mut track = self.clone();
        for tempo in &mut track.tempos {
            tempo.inizio += seconds;
        }
        for cue in &mut track.cues {
            cue.start += seconds;
            cue.end = cue.end.map(|end| end + seconds);
        }
        track
    }

    pub fn file_name(&self) -> &str {
        self.location.rsplit('/').next().unwrap_or(&self.location)
    }
    pub fn stars(&self) -> u8 {
        (self.rating / 51).min(5) as u8
    }
    /// BPM of the first grid segment, or `AverageBpm` without a grid; loop
    /// lengths in the cue sections are counted in these beats.
    pub fn grid_bpm(&self) -> f64 {
        self.tempos.first().map_or(self.average_bpm, |t| t.bpm)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Playlist {
    pub name: String,
    /// `Folder/Sub/Name` under ROOT.
    pub path: String,
    pub is_folder: bool,
    /// `KeyType` for playlists; only "0" (TrackID references) is exportable.
    pub key_type: String,
    /// Index into `Library::playlists` of the containing folder.
    pub parent: Option<usize>,
    pub track_ids: Vec<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct Library {
    pub tracks: Vec<Track>,
    /// Document order, folders before their children.
    pub playlists: Vec<Playlist>,
}

impl Library {
    pub fn load(path: &Path) -> Result<Self> {
        let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&data)
    }

    pub fn parse(data: &[u8]) -> Result<Self> {
        let mut reader = Reader::from_reader(data);
        reader.config_mut().trim_text(true);
        let mut lib = Library::default();
        let mut in_collection = false;
        let mut in_playlists = false;
        let mut current: Option<Track> = None;
        // stack of playlist indices for the NODE nesting (ROOT excluded)
        let mut node_stack: Vec<Option<usize>> = Vec::new();
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf)? {
                Event::Eof => break,
                Event::Start(e) => match e.name().as_ref() {
                    "COLLECTION" => in_collection = true,
                    "PLAYLISTS" => in_playlists = true,
                    "TRACK" if in_collection => current = Some(track_from(&e)?),
                    // Written with a closing tag by some tools.
                    "TRACK" if in_playlists => lib.push_entry(&e, &node_stack)?,
                    "NODE" if in_playlists => {
                        let idx = lib.push_node(&e, &node_stack)?;
                        node_stack.push(idx);
                    }
                    _ => {}
                },
                Event::Empty(e) => match e.name().as_ref() {
                    "TRACK" if in_collection => lib.tracks.push(track_from(&e)?),
                    "TRACK" if in_playlists => lib.push_entry(&e, &node_stack)?,
                    // A value that does not parse is read like a missing one,
                    // as `track_from` reads the track's own numbers: one odd
                    // entry must not fail an export it has no part in.
                    "TEMPO" => {
                        if let Some(t) = current.as_mut() {
                            t.tempos.push(Tempo {
                                inizio: num(&e, "Inizio")?,
                                bpm: num(&e, "Bpm")?,
                                metro: attr(&e, "Metro")?.unwrap_or_default(),
                                battito: num(&e, "Battito")? as u32,
                            });
                        }
                    }
                    "POSITION_MARK" => {
                        if let Some(t) = current.as_mut() {
                            let channel = |name| parsed(&e, name);
                            let rgb = match (channel("Red")?, channel("Green")?, channel("Blue")?) {
                                (Some(r), Some(g), Some(b)) => Some((r, g, b)),
                                _ => None,
                            };
                            let (name, marked, colour) =
                                split_markers(attr(&e, "Name")?.unwrap_or_default());
                            t.cues.push(Cue {
                                name,
                                marked,
                                colour,
                                kind: num(&e, "Type")? as u32,
                                start: num(&e, "Start")?,
                                end: parsed(&e, "End")?,
                                num: parsed(&e, "Num")?.unwrap_or(-1),
                                rgb,
                            });
                        }
                    }
                    "NODE" if in_playlists => {
                        lib.push_node(&e, &node_stack)?;
                    }
                    _ => {}
                },
                Event::End(e) => match e.name().as_ref() {
                    "COLLECTION" => in_collection = false,
                    "PLAYLISTS" => in_playlists = false,
                    "TRACK" if in_collection => {
                        if let Some(t) = current.take() {
                            lib.tracks.push(t);
                        }
                    }
                    "NODE" if in_playlists => {
                        node_stack.pop();
                    }
                    _ => {}
                },
                _ => {}
            }
            buf.clear();
        }
        Ok(lib)
    }

    /// A playlist's `<TRACK Key>`. Only a `KeyType="0"` playlist holds
    /// TrackIDs; another one holds locations and is never exported, so its
    /// entries are left out instead of failing the parse.
    fn push_entry(&mut self, e: &BytesStart, stack: &[Option<usize>]) -> Result<()> {
        if let Some(Some(idx)) = stack.last() {
            let playlist = &mut self.playlists[*idx];
            if playlist.key_type == "0" {
                playlist.track_ids.extend(parsed::<u64>(e, "Key")?);
            }
        }
        Ok(())
    }

    fn push_node(&mut self, e: &BytesStart, stack: &[Option<usize>]) -> Result<Option<usize>> {
        let name = attr(e, "Name")?.unwrap_or_default();
        let ty = attr(e, "Type")?.unwrap_or_default();
        if stack.is_empty() && ty == "0" {
            return Ok(None); // ROOT
        }
        let parent = stack.last().copied().flatten();
        let path = match parent {
            Some(p) => format!("{}/{}", self.playlists[p].path, name),
            None => name.clone(),
        };
        self.playlists.push(Playlist {
            name,
            path,
            is_folder: ty == "0",
            key_type: attr(e, "KeyType")?.unwrap_or_default(),
            parent,
            track_ids: Vec::new(),
        });
        Ok(Some(self.playlists.len() - 1))
    }

    pub fn track(&self, id: u64) -> Option<&Track> {
        self.tracks.iter().find(|t| t.id == id)
    }

    /// Playlist by `Folder/Name` path.
    pub fn playlist(&self, path: &str) -> Option<&Playlist> {
        self.playlists
            .iter()
            .find(|p| p.path == path && !p.is_folder)
    }
}

fn attr(e: &BytesStart, name: &str) -> Result<Option<String>> {
    for a in e.attributes() {
        let a = a?;
        if a.key.as_ref() == name {
            #[allow(deprecated)]
            return Ok(Some(a.unescape_value()?.into_owned()));
        }
    }
    Ok(None)
}

fn num(e: &BytesStart, name: &str) -> Result<f64> {
    Ok(parsed(e, name)?.unwrap_or(0.0))
}

/// The attribute as a number, `None` when it is missing or does not parse.
fn parsed<T: std::str::FromStr>(e: &BytesStart, name: &str) -> Result<Option<T>> {
    Ok(attr(e, name)?.and_then(|v| v.trim().parse().ok()))
}

fn track_from(e: &BytesStart) -> Result<Track> {
    let mut t = Track::default();
    for a in e.attributes() {
        let a = a?;
        #[allow(deprecated)]
        let v = a.unescape_value()?.into_owned();
        let n = || v.trim().parse::<u64>().unwrap_or(0);
        match a.key.as_ref() {
            "TrackID" => t.id = n(),
            "Name" => t.name = v,
            "Artist" => t.artist = v,
            "Composer" => t.composer = v,
            "Album" => t.album = v,
            "Grouping" => t.grouping = v,
            "Genre" => t.genre = v,
            "Kind" => t.kind = v,
            "Size" => t.size = n(),
            // Lexicon writes the exact length ("341.8122448979592"); rekordbox
            // truncates to whole seconds.
            "TotalTime" => t.total_time = v.trim().parse::<f64>().map_or(0, |s| s as u32),
            "DiscNumber" => t.disc_number = n() as u32,
            "TrackNumber" => t.track_number = n() as u32,
            "Year" => t.year = n() as u32,
            "AverageBpm" => t.average_bpm = v.trim().parse().unwrap_or(0.0),
            "DateAdded" => t.date_added = v,
            "BitRate" => t.bit_rate = n() as u32,
            "SampleRate" => t.sample_rate = n() as u32,
            "Comments" => t.comments = v,
            "PlayCount" => t.play_count = n() as u32,
            "Rating" => t.rating = n() as u32,
            // A value that is no `file://` URL stays as written: no such file
            // exists, so a playlist that uses the track reports it missing,
            // and every other playlist exports (issue #323).
            "Location" => {
                t.location = baken_core::cdjsafe::decode_location(&v).unwrap_or(v);
            }
            "Remixer" => t.remixer = v,
            "Tonality" => t.tonality = v,
            "Label" => t.label = v,
            "Mix" => t.mix = v,
            "Colour" => {
                t.colour = u32::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok();
            }
            _ => {}
        }
    }
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<DJ_PLAYLISTS Version="1.0.0">
  <PRODUCT Name="rekordbox" Version="7.2.18" Company="AlphaTheta"/>
  <COLLECTION Entries="2">
    <TRACK TrackID="352" Name="Unreal" Artist="XamarA" Album="" Genre="Techno" Kind="MP3 File" Size="18920358" TotalTime="472" DiscNumber="0" TrackNumber="0" Year="0" AverageBpm="128.00" DateAdded="2023-09-06" BitRate="320" SampleRate="48000" Comments="" PlayCount="1" Rating="153" Location="file://localhost/Volumes/X/Music/Unreal.mp3" Remixer="" Tonality="1A" Label="" Mix="" Colour="0xFFFF00">
      <TEMPO Inizio="0.281" Bpm="128.00" Metro="4/4" Battito="1"/>
      <POSITION_MARK Name="" Type="0" Start="0.281" Num="-1"/>
      <POSITION_MARK Name="" Type="0" Start="15.280" Num="1" Red="40" Green="226" Blue="20"/>
      <POSITION_MARK Name="[active] lp" Type="4" Start="30.000" End="33.750" Num="-1"/>
    </TRACK>
    <TRACK TrackID="2" Name="&amp;" Artist="A" Kind="FLAC File" Size="1" TotalTime="1" AverageBpm="0" Location="file://localhost/V/22.%20%E7%9B%BE.flac" Tonality=""/>
  </COLLECTION>
  <PLAYLISTS>
    <NODE Type="0" Name="ROOT" Count="2">
      <NODE Name="Sets" Type="0" Count="1">
        <NODE Name="Friday" Type="1" KeyType="0" Entries="2">
          <TRACK Key="352"/>
          <TRACK Key="2"/>
        </NODE>
      </NODE>
      <NODE Name="Empty" Type="1" KeyType="0" Entries="0"/>
    </NODE>
  </PLAYLISTS>
</DJ_PLAYLISTS>"#;

    #[test]
    fn parses_tracks_children_and_tree() {
        let lib = Library::parse(SAMPLE.as_bytes()).unwrap();
        assert_eq!(lib.tracks.len(), 2);
        let t = &lib.tracks[0];
        assert_eq!((t.id, t.stars(), t.colour), (352, 3, Some(0xFFFF00)));
        assert_eq!(t.location, "/Volumes/X/Music/Unreal.mp3");
        assert_eq!(t.tempos.len(), 1);
        assert_eq!(t.cues.len(), 3);
        assert!(t.cues[1].is_hot() && t.cues[1].rgb == Some((40, 226, 20)));
        assert!(t.cues[2].is_loop() && t.cues[2].end == Some(33.75));
        assert_eq!((t.cues[2].name.as_str(), t.cues[2].marked), ("lp", true));
        assert!(!t.cues[0].marked);
        assert_eq!(lib.tracks[1].name, "&");
        assert_eq!(lib.tracks[1].file_name(), "22. 盾.flac");
        let paths: Vec<_> = lib
            .playlists
            .iter()
            .map(|p| (p.path.as_str(), p.is_folder))
            .collect();
        assert_eq!(
            paths,
            vec![("Sets", true), ("Sets/Friday", false), ("Empty", false)]
        );
        assert_eq!(lib.playlist("Sets/Friday").unwrap().track_ids, vec![352, 2]);
        assert_eq!(lib.playlists[1].parent, Some(0));
    }

    #[test]
    fn reads_a_track_as_lexicon_writes_it() {
        // Attributes from a Lexicon "Sync to Rekordbox" XML (issue #185).
        let xml = r#"<DJ_PLAYLISTS Version="1.0.0"><COLLECTION Entries="1">
<TRACK TrackID="24491171" Name="A &amp; B" Kind="WAV File" Size="1297040" TotalTime="341.8122448979592" DiscNumber="" TrackNumber="0" AverageBpm="" BitRate="2116" SampleRate="44100" Location="file://localhost/Users/dj/Music/A%20&amp;%20B,%20H%C3%84WK.wav" Tonality="" Colour="" Lyricist=""/>
</COLLECTION></DJ_PLAYLISTS>"#;
        let t = &Library::parse(xml.as_bytes()).unwrap().tracks[0];
        assert_eq!((t.total_time, t.disc_number, t.average_bpm), (341, 0, 0.0));
        assert_eq!(t.colour, None);
        assert_eq!(t.location, "/Users/dj/Music/A & B, HÄWK.wav");
    }

    #[test]
    fn markers_are_read_and_left_out_of_the_name() {
        let split = |n: &str| split_markers(n.to_string());
        let name = |n: &str| n.to_string();
        assert_eq!(split("[active] Build"), (name("Build"), true, None));
        assert_eq!(split(" [Active]Drop"), (name("Drop"), true, None));
        assert_eq!(split("[ACTIVE]"), (String::new(), true, None));
        assert_eq!(
            split("Build [active]"),
            (name("Build [active]"), false, None)
        );
        assert_eq!(split("[act"), (name("[act"), false, None));
        assert_eq!(split("ワーズワース"), (name("ワーズワース"), false, None));

        assert_eq!(split("[pink]"), (String::new(), false, Some(1)));
        assert_eq!(split("[Red] Drop"), (name("Drop"), false, Some(2)));
        assert_eq!(split("[PURPLE]Outro"), (name("Outro"), false, Some(8)));
        assert_eq!(
            split("[active][aqua] Build"),
            (name("Build"), true, Some(6))
        );
        assert_eq!(
            split("[blue] [active] Build"),
            (name("Build"), true, Some(7))
        );
        // a second colour, and a word that is no marker, stay in the name
        assert_eq!(split("[red][blue] x"), (name("[blue] x"), false, Some(2)));
        assert_eq!(split("[intro] x"), (name("[intro] x"), false, None));
        assert_eq!(split(" Drop [red]"), (name(" Drop [red]"), false, None));
    }

    #[test]
    fn active_loop_warnings() {
        let cue = |start: f64, kind: u32, num: i32| Cue {
            start,
            kind,
            end: (kind == 4).then_some(start + 4.0),
            num,
            marked: true,
            ..Default::default()
        };
        let track = |cues: Vec<Cue>| Track {
            name: "T".into(),
            cues,
            ..Default::default()
        };
        // a marked memory loop and its marked hot copy: one active loop
        let one = track(vec![cue(8.0, 4, -1), cue(8.0, 4, 0)]);
        assert_eq!(active_loop(&one.cues).map(|c| c.start), Some(8.0));
        assert_eq!(ActiveLoopWarning::check(&one), None);
        let two = track(vec![cue(40.0, 4, -1), cue(20.0, 4, -1)]);
        assert_eq!(
            ActiveLoopWarning::check(&two),
            Some(ActiveLoopWarning::Several {
                track: "T".into(),
                count: 2,
                used: 20.0
            })
        );
        let cue_only = track(vec![cue(5.0, 0, -1), cue(5.0, 0, 1)]);
        assert_eq!(active_loop(&cue_only.cues).map(|c| c.start), None);
        assert!(matches!(
            ActiveLoopWarning::check(&cue_only),
            Some(ActiveLoopWarning::NotAMemoryLoop { .. })
        ));
        assert_eq!(ActiveLoopWarning::check(&track(Vec::new())), None);
    }

    /// Issue #323: none of these has anything to do with the tracks a run
    /// exports, and each used to fail the parse.
    #[test]
    fn odd_entries_do_not_fail_the_parse() {
        let xml = r#"<DJ_PLAYLISTS><COLLECTION Entries="3">
<TRACK TrackID="1" Name="Fine" Location="file://localhost/m/fine.wav">
  <POSITION_MARK Name="" Type="0" Start="1.5" Num="" Red="" Green="1" Blue="2"/>
  <POSITION_MARK Name="" Type="4" Start="2.0" End="soon" Num="3"/>
  <TEMPO Inizio="" Bpm="fast" Metro="4/4" Battito="1"/>
</TRACK>
<TRACK TrackID="2" Name="Windows" Location="C:\Music\track.mp3"/>
<TRACK TrackID="3" Name="Escape" Location="file://localhost/m/100%zz.wav"/>
</COLLECTION><PLAYLISTS><NODE Type="0" Name="ROOT" Count="2">
<NODE Name="By location" Type="1" KeyType="1" Entries="1"><TRACK Key="file://localhost/m/fine.wav"/></NODE>
<NODE Name="Closing tags" Type="1" KeyType="0" Entries="2"><TRACK Key="1"></TRACK><TRACK Key="x"/><TRACK Key="3"/></NODE>
</NODE></PLAYLISTS></DJ_PLAYLISTS>"#;
        let lib = Library::parse(xml.as_bytes()).unwrap();

        let cues = &lib.tracks[0].cues;
        assert_eq!((cues[0].num, cues[0].rgb, cues[0].start), (-1, None, 1.5));
        assert_eq!((cues[1].num, cues[1].end), (3, None));
        assert_eq!(lib.tracks[0].tempos[0].bpm, 0.0);
        assert_eq!(lib.tracks[1].location, r"C:\Music\track.mp3");
        assert_eq!(lib.tracks[2].location, "file://localhost/m/100%zz.wav");
        assert!(lib.playlists[0].track_ids.is_empty());
        assert_eq!(lib.playlists[1].track_ids, [1, 3]);
    }
}
