//! The source's tags and cover for the MP3 (issue #416), as ffmpeg carried
//! them with `-map_metadata 0 -id3v2_version 3`: every format's own names
//! become ffmpeg's generic keys, those it has an ID3 frame for get that
//! frame, and the rest go into `TXXX` under their key. The table was taken
//! from ffmpeg 9.1's output for one file of each format; the test in
//! `transcode.rs` compares against the ffmpeg on the machine.

use image::imageops::{self, FilterType};
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use std::path::Path;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{
    MetadataOptions, MetadataRevision, StandardVisualKey, Tag as Read, Visual,
};

use super::id3::Tag;

/// The longest side of the cover, as ffmpeg scaled it.
const COVER_SIDE: u32 = 500;
/// Close to ffmpeg's `mjpeg -q:v 2`.
const COVER_QUALITY: u8 = 94;

/// Where the tags come from, by [`super::SourceInfo::container`].
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// ID3v2 frames: MP3, and AIFF, which also has text chunks of its own.
    Id3,
    /// Vorbis comments: FLAC and Ogg.
    Vorbis,
    Mp4,
    /// `LIST`/`INFO` of a WAV file.
    Riff,
}

/// ffmpeg's generic keys in the order they were first set; a key is one
/// whatever its case.
#[derive(Default)]
struct Dict(Vec<(String, String)>);

impl Dict {
    fn at(&mut self, key: &str) -> Option<&mut String> {
        self.0
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    }

    fn set(&mut self, key: &str, value: String) {
        match self.at(key) {
            Some(v) => *v = value,
            None => self.0.push((key.to_string(), value)),
        }
    }
}

const ID3_KEYS: &[(&str, &str)] = &[
    ("TALB", "album"),
    ("TCOM", "composer"),
    ("TCON", "genre"),
    ("TCOP", "copyright"),
    ("TENC", "encoded_by"),
    ("TIT2", "title"),
    ("TLAN", "language"),
    ("TPE1", "artist"),
    ("TPE2", "album_artist"),
    ("TPE3", "performer"),
    ("TPOS", "disc"),
    ("TPUB", "publisher"),
    ("TRCK", "track"),
    ("TSSE", "encoder"),
    ("USLT", "lyrics"),
    ("TCMP", "compilation"),
    ("TDRC", "date"),
    ("TDRL", "date"),
    ("TDEN", "creation_time"),
    ("TSOA", "album-sort"),
    ("TSOP", "artist-sort"),
    ("TSOT", "title-sort"),
    ("TSST", "disc_subtitle"),
    ("TIT1", "grouping"),
    // AIFF's own chunks
    ("NAME", "title"),
    ("AUTH", "artist"),
    ("(c) ", "copyright"),
    ("ANNO", "comment"),
];

const VORBIS_KEYS: &[(&str, &str)] = &[
    ("ALBUMARTIST", "album_artist"),
    ("TRACKNUMBER", "track"),
    ("DISCNUMBER", "disc"),
    ("DESCRIPTION", "comment"),
];

const MP4_KEYS: &[(&str, &str)] = &[
    ("©nam", "title"),
    ("©trk", "title"),
    ("©ART", "artist"),
    ("©aut", "artist"),
    ("aART", "album_artist"),
    ("©alb", "album"),
    ("©day", "date"),
    ("©gen", "genre"),
    ("gnre", "genre"),
    ("©wrt", "composer"),
    ("©com", "composer"),
    ("©cmt", "comment"),
    ("©inf", "comment"),
    ("cprt", "copyright"),
    ("©cpy", "copyright"),
    ("©grp", "grouping"),
    ("©lyr", "lyrics"),
    ("cpil", "compilation"),
    ("trkn", "track"),
    ("disk", "disc"),
    ("desc", "description"),
    ("ldes", "synopsis"),
    ("catg", "category"),
    ("keyw", "keywords"),
    ("pgap", "gapless_playback"),
    ("pcst", "podcast"),
    ("purd", "purchase_date"),
    ("rtng", "rating"),
    ("stik", "media_type"),
    ("soaa", "sort_album_artist"),
    ("soal", "sort_album"),
    ("soar", "sort_artist"),
    ("soco", "sort_composer"),
    ("sonm", "sort_name"),
    ("©ope", "original_artist"),
    ("©prf", "performers"),
    ("©st3", "subtitle"),
    ("©too", "encoder"),
    ("©enc", "encoder"),
    ("©swr", "encoder"),
];

const RIFF_KEYS: &[(&str, &str)] = &[
    ("IART", "artist"),
    ("ICMT", "comment"),
    ("ICOP", "copyright"),
    ("ICRD", "date"),
    ("IGNR", "genre"),
    ("ILNG", "language"),
    ("INAM", "title"),
    ("IPRD", "album"),
    ("IPRT", "track"),
    ("ITRK", "track"),
    ("ISFT", "encoder"),
    ("ISMP", "timecode"),
    ("ITCH", "encoded_by"),
];

/// Generic keys with a frame of their own.
const FRAMES: &[(&str, &[u8; 4])] = &[
    ("title", b"TIT2"),
    ("artist", b"TPE1"),
    ("album", b"TALB"),
    ("album_artist", b"TPE2"),
    ("genre", b"TCON"),
    ("track", b"TRCK"),
    ("disc", b"TPOS"),
    ("composer", b"TCOM"),
    ("copyright", b"TCOP"),
    ("publisher", b"TPUB"),
    ("language", b"TLAN"),
    ("performer", b"TPE3"),
];

/// Text frames ffmpeg writes under their own name when a key is one.
const TEXT_FRAMES: &[&str] = &[
    "TALB", "TBPM", "TCOM", "TCON", "TCOP", "TDLY", "TENC", "TEXT", "TFLT", "TIT1", "TIT2", "TIT3",
    "TKEY", "TLAN", "TLEN", "TMED", "TOAL", "TOFN", "TOLY", "TOPE", "TOWN", "TPE1", "TPE2", "TPE3",
    "TPE4", "TPOS", "TPUB", "TRCK", "TRSN", "TRSO", "TSRC", "TSSE", "TDAT", "TIME", "TORY", "TRDA",
    "TSIZ", "TYER",
];

fn lookup(table: &[(&str, &'static str)], key: &str, any_case: bool) -> Option<&'static str> {
    table
        .iter()
        .find(|(k, _)| match any_case {
            true => k.eq_ignore_ascii_case(key),
            false => *k == key,
        })
        .map(|(_, v)| *v)
}

fn sub_field(tag: &Read, name: &str) -> Option<String> {
    let fields = tag.raw.sub_fields.as_ref()?;
    let field = fields.iter().find(|f| f.field == name)?;
    Some(field.value.to_string()).filter(|v| !v.is_empty())
}

/// Put one tag of the source into `dict` under ffmpeg's key for it.
fn take(kind: Kind, tag: &Read, dict: &mut Dict) {
    let (key, value) = (tag.raw.key.as_str(), tag.raw.value.to_string());
    match kind {
        Kind::Id3 => {
            let named = match key {
                // symphonia also hands a frame it has no name for out this
                // way, under the frame's id (`TCMP`)
                "TXXX" => sub_field(tag, "DESCRIPTION")
                    .map(|d| lookup(ID3_KEYS, &d, false).map_or(d, str::to_string)),
                // ffmpeg's own names: `comment`, `comment-eng`,
                // `comment-<description>-eng`, and the same for lyrics
                "COMM" | "USLT" => {
                    let mut name = String::from(if key == "COMM" { "comment" } else { "lyrics" });
                    let language =
                        sub_field(tag, "LANGUAGE").filter(|l| l.len() == 3 && l != "und");
                    let description = match key {
                        "COMM" => sub_field(tag, "SHORT_DESCRIPTION"),
                        _ => sub_field(tag, "DESCRIPTION"),
                    };
                    for part in [description, language].into_iter().flatten() {
                        name = format!("{name}-{part}");
                    }
                    Some(name)
                }
                // merged into `date` once every frame is in
                "TYER" | "TDAT" => Some(key.to_string()),
                _ => lookup(ID3_KEYS, key, false)
                    .map(str::to_string)
                    .or_else(|| key.starts_with('T').then(|| key.to_string())),
            };
            if let Some(name) = named {
                dict.set(&name, value);
            }
        }
        Kind::Vorbis => {
            let name = lookup(VORBIS_KEYS, key, true).unwrap_or(key);
            match dict.at(name) {
                // symphonia hands "3/12" out twice, as number and as total
                Some(old) if *old == value => {}
                Some(old) => *old = format!("{old};{value}"),
                None => dict.set(name, value),
            }
        }
        Kind::Mp4 => {
            let free_form = key
                .starts_with("----")
                .then(|| key.rsplit(':').next().unwrap_or(key));
            let Some(name) = free_form.or_else(|| lookup(MP4_KEYS, key, false)) else {
                return;
            };
            match (key, dict.at(name)) {
                // number, then total
                ("trkn" | "disk", Some(old)) => *old = format!("{old}/{value}"),
                _ => dict.set(name, value),
            }
        }
        // symphonia hands out none; see `riff_info`
        Kind::Riff => {}
    }
}

/// The `LIST`/`INFO` entries of a WAV file, which symphonia does not hand
/// out: chunk ids and their text. Only chunk headers and the list are read.
fn riff_info(path: &Path) -> Option<Vec<(String, String)>> {
    use std::io::{Read as _, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 12];
    file.read_exact(&mut head).ok()?;
    if &head[..4] != b"RIFF" || &head[8..] != b"WAVE" {
        return None;
    }
    let mut entries = Vec::new();
    let mut chunk = [0u8; 8];
    while file.read_exact(&mut chunk).is_ok() {
        let size = u64::from(u32::from_le_bytes(chunk[4..].try_into().ok()?));
        if &chunk[..4] != b"LIST" || !(4..=1 << 20).contains(&size) {
            file.seek(SeekFrom::Current((size + size % 2) as i64))
                .ok()?;
            continue;
        }
        let mut list = vec![0u8; size as usize];
        file.read_exact(&mut list).ok()?;
        file.seek(SeekFrom::Current((size % 2) as i64)).ok()?;
        if &list[..4] != b"INFO" {
            continue;
        }
        let mut at = 4;
        while let Some(header) = list.get(at..at + 8) {
            let len = u32::from_le_bytes(header[4..].try_into().ok()?) as usize;
            let text = list.get(at + 8..at + 8 + len)?;
            let text = text.split(|&b| b == 0).next().unwrap_or_default();
            entries.push((
                String::from_utf8_lossy(&header[..4]).into_owned(),
                String::from_utf8_lossy(text).into_owned(),
            ));
            at += 8 + len + len % 2;
        }
    }
    Some(entries)
}

/// `TYER` and `TDAT` (day, then month) of an ID3v2.3 source as one `date`.
fn merge_date(dict: &mut Dict) {
    let Some(at) = dict.0.iter().position(|(k, _)| k == "TYER") else {
        return;
    };
    let year = dict.0[at].1.clone();
    let day = dict
        .0
        .iter()
        .position(|(k, _)| k == "TDAT")
        .map(|i| dict.0.remove(i).1);
    let at = dict
        .0
        .iter()
        .position(|(k, _)| k == "TYER")
        .expect("found above");
    let date = match day {
        Some(d) if d.len() == 4 && d.is_ascii() => format!("{year}-{}-{}", &d[2..], &d[..2]),
        _ => year,
    };
    // A file with a `TDRC` as well keeps the year frame's date, as ffmpeg
    // wrote it for one from Beatport.
    dict.0
        .retain(|(k, _)| k != "TYER" && !k.eq_ignore_ascii_case("date"));
    dict.0.insert(at.min(dict.0.len()), ("date".into(), date));
}

/// `value` as `TYER` and, with a month and a day, `TDAT`; `false` when it
/// does not start with a year.
fn date_frames(value: &str, tag: &mut Tag) -> bool {
    let b = value.as_bytes();
    let digits =
        |r: std::ops::Range<usize>| b.get(r).is_some_and(|d| d.iter().all(u8::is_ascii_digit));
    if !digits(0..4) || !matches!(b.get(4), None | Some(b'-')) {
        return false;
    }
    tag.text(b"TYER", &value[..4]);
    if b.len() >= 10 && digits(5..7) && b[7] == b'-' && digits(8..10) {
        tag.text(b"TDAT", &format!("{}{}", &value[8..10], &value[5..7]));
    }
    true
}

fn frames(dict: &Dict, tag: &mut Tag) {
    for (key, value) in &dict.0 {
        let lower = key.to_ascii_lowercase();
        if value.is_empty() || matches!(lower.as_str(), "encoder" | "encoded_by" | "creation_time")
        {
            continue;
        }
        // `comment-<description>-<language>`, either part optional
        let long_text = [("comment", b"COMM"), ("lyrics", b"USLT")]
            .into_iter()
            .find_map(|(name, id)| {
                let rest = lower.strip_prefix(name)?;
                let rest = key.get(key.len() - rest.len()..)?;
                match rest.strip_prefix('-') {
                    None => rest.is_empty().then_some((id, "und", "")),
                    Some(parts) => Some(match parts.rsplit_once('-') {
                        Some((description, language)) if language.len() == 3 => {
                            (id, language, description)
                        }
                        None if parts.len() == 3 => (id, parts, ""),
                        _ => (id, "und", parts),
                    }),
                }
            });
        if let Some((id, language, description)) = long_text {
            // iTunes' loudness and gapless notes describe the source's audio
            if !description.starts_with("iTun") {
                tag.long_text(id, language, description, value);
            }
        } else if key.starts_with("iTun") {
        } else if let Some((_, id)) = FRAMES.iter().find(|(k, _)| *k == lower) {
            tag.text(id, value);
        } else if lower == "date" && date_frames(value, tag) {
        } else if let Some(id) = TEXT_FRAMES.iter().find(|f| *f == key) {
            tag.text(id.as_bytes().try_into().expect("four letters"), value);
        } else {
            tag.user_text(key, value);
        }
    }
}

/// `picture` as a baseline JPEG no larger than 500 by 500, never enlarged.
fn cover(picture: &[u8]) -> Option<Vec<u8>> {
    let mut image = image::load_from_memory(picture).ok()?.to_rgb8();
    let (w, h) = image.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    if w > COVER_SIDE || h > COVER_SIDE {
        let scale = f64::from(COVER_SIDE) / f64::from(w.max(h));
        let fit = |n: u32| ((f64::from(n) * scale).round() as u32).clamp(1, COVER_SIDE);
        image = imageops::resize(&image, fit(w), fit(h), FilterType::Lanczos3);
    }
    let mut jpeg = Vec::new();
    let mut encoder = Encoder::new(&mut jpeg, COVER_QUALITY);
    encoder.set_sampling_factor(SamplingFactor::R_4_2_0);
    encoder
        .encode(
            image.as_raw(),
            image.width() as u16,
            image.height() as u16,
            ColorType::Rgb,
        )
        .ok()?;
    Some(jpeg)
}

/// The tag for the transcode of `src`: its own tags, `note` (a `TXXX` name
/// and value), and its cover. A source whose tags cannot be read gets the
/// note alone.
pub(super) fn tag(src: &Path, container: &str, note: (&str, &str)) -> Tag {
    let kind = match container {
        "flac" | "ogg" => Kind::Vorbis,
        "wav" => Kind::Riff,
        c if c.contains("mp4") => Kind::Mp4,
        _ => Kind::Id3,
    };
    let mut dict = Dict::default();
    let mut visuals: Vec<Visual> = Vec::new();
    let mut read = |rev: &MetadataRevision| {
        rev.media.tags.iter().for_each(|t| take(kind, t, &mut dict));
        visuals.extend(rev.media.visuals.iter().cloned());
    };
    let mut hint = Hint::new();
    if let Some(ext) = src.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let format = std::fs::File::open(src).ok().and_then(|file| {
        let stream = MediaSourceStream::new(Box::new(file), Default::default());
        let (format, metadata) = (FormatOptions::default(), MetadataOptions::default());
        symphonia::default::get_probe()
            .probe(&hint, stream, format, metadata)
            .ok()
    });
    if let Some(mut format) = format {
        let mut log = format.metadata();
        while let Some(rev) = log.pop() {
            read(&rev);
        }
        if let Some(rev) = log.current() {
            read(rev);
        }
    }
    if kind == Kind::Riff {
        for (id, value) in riff_info(src).unwrap_or_default() {
            dict.set(lookup(RIFF_KEYS, &id, false).unwrap_or(&id), value);
        }
    }
    merge_date(&mut dict);
    dict.set(note.0, note.1.to_string());

    let mut tag = Tag::default();
    frames(&dict, &mut tag);
    let front = visuals
        .iter()
        .position(|v| v.usage == Some(StandardVisualKey::FrontCover))
        .unwrap_or(0);
    if let Some(jpeg) = visuals.get(front).and_then(|v| cover(&v.data)) {
        tag.cover(&jpeg);
    }
    tag
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut dict = Dict::default();
        for (key, value) in entries {
            dict.set(key, value.to_string());
        }
        merge_date(&mut dict);
        let mut tag = Tag::default();
        frames(&dict, &mut tag);
        let bytes = tag.bytes();
        bytes[10..bytes.len() - 10].to_vec()
    }

    /// What ffmpeg 9.1 made of the same keys.
    #[test]
    fn comments_keep_their_language_and_description() {
        assert_eq!(
            written(&[
                ("comment-Other-eng", "described"),
                ("comment-eng", "plain"),
                ("comment", "x")
            ]),
            b"COMM\0\0\0\x14\0\0\0engOther\0described\0\
              COMM\0\0\0\x0b\0\0\0eng\0plain\0\
              COMM\0\0\0\x07\0\0\0und\0x\0"
        );
        assert_eq!(
            written(&[("lyrics-jpn", "la")]),
            b"USLT\0\0\0\x08\0\0\0jpn\0la\0"
        );
    }

    #[test]
    fn itunes_notes_on_the_source_audio_are_left_out() {
        let none = written(&[
            ("iTunNORM", " 0000 1111"),
            ("iTunPGAP", "0"),
            ("comment-iTunNORM-eng", " 0000 1111"),
            ("encoder", "Lavf63"),
            ("encoded_by", "Somebody"),
        ]);
        assert!(none.is_empty());
    }

    #[test]
    fn an_id3v2_3_date_comes_back_as_it_was() {
        assert_eq!(
            written(&[("TYER", "2024"), ("TDAT", "1705")]),
            b"TYER\0\0\0\x06\0\0\x002024\0TDAT\0\0\0\x06\0\0\x001705\0"
        );
        assert_eq!(
            written(&[("date", "1999")]),
            b"TYER\0\0\0\x06\0\0\x001999\0"
        );
        assert_eq!(
            written(&[("date", "May 1999")]),
            b"TXXX\0\0\0\x0f\0\0\0date\0May 1999\0"
        );
    }
}
