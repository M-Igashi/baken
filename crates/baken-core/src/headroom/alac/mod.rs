//! Apple Lossless gain without ffmpeg (issue #413): symphonia decodes each
//! packet to the stream's own integers, the samples are scaled the way
//! `pcm` scales WAV and AIFF, and [`encoder`] writes a packet of the same
//! length in its place.
//!
//! The file keeps its boxes in their order, each as it was, except for
//! three. `mdat` holds the new packets. In `moov` the sample sizes
//! (`stsz`), the chunk offsets (`stco` or `co64`), and the largest packet
//! and average bitrate in the `alac` configuration are written for them,
//! and the ReplayGain items leave `ilst` (#327). Durations, the chunk map,
//! the cover, and every other tag do not move, because a packet still
//! holds the samples it held.
//!
//! ALAC has no checksum, so the new file is decoded once more and compared
//! with what was meant to be written before it takes the place of the old
//! one.

mod encoder;

use super::{replaygain, tags};
use anyhow::{ensure, Context, Result};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

/// A `moov` larger than this is not read: it holds tables and tags, and a
/// cover of a few megabytes at most.
const MAX_MOOV: u64 = 256 << 20;
/// The longest packet symphonia's decoder takes.
const MAX_FRAME_LENGTH: u32 = 4096 * 16;
/// What a sample table may hold besides the five boxes read here: sample
/// groups and padding, none of which points into the file.
const PASSIVE_TABLES: [&[u8; 4]; 3] = [b"sgpd", b"sbgp", b"free"];

struct TopBox {
    kind: [u8; 4],
    pos: u64,
    size: u64,
    header: u64,
}

/// The file's boxes, when they cover it from its first byte to its last.
fn top_boxes(file: &mut File) -> io::Result<Option<Vec<TopBox>>> {
    let end = file.seek(SeekFrom::End(0))?;
    let mut boxes = Vec::new();
    let mut pos = 0;
    while pos < end {
        if end - pos < 8 {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(pos))?;
        let mut head = [0u8; 16];
        file.read_exact(&mut head[..8])?;
        let (size, header) = match u32::from_be_bytes([head[0], head[1], head[2], head[3]]) {
            0 => (end - pos, 8),
            1 if end - pos >= 16 => {
                file.read_exact(&mut head[8..])?;
                (u64::from_be_bytes(head[8..].try_into().expect("8")), 16)
            }
            1 => return Ok(None),
            n => (u64::from(n), 8),
        };
        if size < header || size > end - pos {
            return Ok(None);
        }
        boxes.push(TopBox {
            kind: [head[4], head[5], head[6], head[7]],
            pos,
            size,
            header,
        });
        pos += size;
    }
    Ok(Some(boxes))
}

/// The boxes and the `moov` of a file with one `moov`, audio in `mdat`, and
/// no fragments.
fn read(file: &mut File) -> io::Result<Option<(Vec<TopBox>, Vec<u8>)>> {
    let Some(boxes) = top_boxes(file)? else {
        return Ok(None);
    };
    let count = |kind: &[u8; 4]| boxes.iter().filter(|b| &b.kind == kind).count();
    if count(b"moov") != 1 || count(b"mdat") == 0 || count(b"moof") != 0 {
        return Ok(None);
    }
    let at = boxes.iter().find(|b| &b.kind == b"moov").expect("counted");
    if at.header != 8 || at.size > MAX_MOOV {
        return Ok(None);
    }
    let mut moov = vec![0u8; at.size as usize];
    file.seek(SeekFrom::Start(at.pos))?;
    file.read_exact(&mut moov)?;
    Ok(Some((boxes, moov)))
}

fn be32(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

/// The boxes that fill `span` of `buf`, as their type and their own span;
/// `None` when they do not fill it exactly.
fn children(buf: &[u8], span: Range<usize>) -> Option<Vec<([u8; 4], Range<usize>)>> {
    let mut out = Vec::new();
    let mut pos = span.start;
    while pos < span.end {
        let size = be32(buf, pos)? as usize;
        if size < 8 || size > span.end - pos {
            return None;
        }
        let kind = buf[pos + 4..pos + 8].try_into().expect("4");
        out.push((kind, pos..pos + size));
        pos += size;
    }
    Some(out)
}

/// The only child of that type in `span`.
fn child(buf: &[u8], span: Range<usize>, kind: &[u8; 4]) -> Option<Range<usize>> {
    let mut found = children(buf, span)?.into_iter().filter(|(k, _)| k == kind);
    let (_, at) = found.next()?;
    found.next().is_none().then_some(at)
}

fn body(at: &Range<usize>) -> Range<usize> {
    at.start + 8..at.end
}

/// Where the one audio track's numbers lie in the `moov` buffer.
struct Track {
    frame_length: usize,
    bits: u32,
    channels: usize,
    rate: u32,
    /// The 24-byte `alac` configuration.
    cookie: usize,
    /// The average bitrate of a `btrt` box beside it.
    bitrate: Option<usize>,
    /// The first entry of `stsz`.
    sizes: usize,
    /// The first entry of `stco` or `co64`.
    offsets: usize,
    /// `co64`: the offsets are 64 bits wide.
    wide: bool,
    /// How many packets each chunk holds.
    chunks: Vec<u32>,
}

impl Track {
    fn packets(&self) -> usize {
        self.chunks.iter().map(|&n| n as usize).sum()
    }
}

/// The track of a `moov` holding one track of mono or stereo Apple
/// Lossless and nothing else that points into the file.
fn track(moov: &[u8]) -> Option<Track> {
    let top = children(moov, 8..moov.len())?;
    if top.iter().any(|(kind, _)| kind == b"mvex") {
        return None;
    }
    let trak = child(moov, 8..moov.len(), b"trak")?;
    let mdia = child(moov, body(&trak), b"mdia")?;
    let hdlr = child(moov, body(&mdia), b"hdlr")?;
    if moov.get(hdlr.start + 16..hdlr.start + 20)? != b"soun" {
        return None;
    }
    let minf = child(moov, body(&mdia), b"minf")?;
    let stbl = child(moov, body(&minf), b"stbl")?;
    let tables = children(moov, body(&stbl))?;
    let read = [b"stsd", b"stts", b"stsc", b"stsz", b"stco", b"co64"];
    if !tables
        .iter()
        .all(|(kind, _)| read.contains(&kind) || PASSIVE_TABLES.contains(&kind))
    {
        return None;
    }
    let table = |kind: &[u8; 4]| child(moov, body(&stbl), kind);

    // One sample entry: the audio fields of version 0, then its boxes.
    let stsd = table(b"stsd")?;
    let entry = stsd.start + 16;
    let entry_end = entry + be32(moov, entry)? as usize;
    if be32(moov, stsd.start + 12)? != 1
        || entry_end != stsd.end
        || moov.get(entry + 4..entry + 8)? != b"alac"
        || moov.get(entry + 16..entry + 18)? != [0, 0]
    {
        return None;
    }
    let config = child(moov, entry + 36..entry_end, b"alac")?;
    if config.len() != 36 {
        return None;
    }
    let cookie = config.start + 12;
    let c = &moov[cookie..cookie + 24];
    let frame_length = be32(c, 0)?;
    let (version, bits, golomb, channels) = (c[4], u32::from(c[5]), &c[6..9], usize::from(c[9]));
    if version != 0
        || !(1..=MAX_FRAME_LENGTH).contains(&frame_length)
        || ![16, 20, 24, 32].contains(&bits)
        || golomb != [encoder::PB as u8, encoder::MB as u8, encoder::KB as u8]
        || !(1..=2).contains(&channels)
    {
        return None;
    }
    let bitrate = child(moov, entry + 36..entry_end, b"btrt")
        .filter(|b| b.len() == 20)
        .map(|b| b.start + 16);

    // Sizes one by one: a fixed size is for PCM.
    let stsz = table(b"stsz")?;
    let packets = be32(moov, stsz.start + 16)? as usize;
    if be32(moov, stsz.start + 12)? != 0 || stsz.len() != 20 + 4 * packets {
        return None;
    }
    let (offsets, wide) = match (table(b"stco"), table(b"co64")) {
        (Some(at), None) => (at, false),
        (None, Some(at)) => (at, true),
        _ => return None,
    };
    let count = be32(moov, offsets.start + 12)? as usize;
    if offsets.len() != 16 + count * if wide { 8 } else { 4 } {
        return None;
    }

    // `stsc` names the first chunk of every run of equally filled chunks.
    let stsc = table(b"stsc")?;
    let runs = be32(moov, stsc.start + 12)? as usize;
    if stsc.len() != 16 + 12 * runs {
        return None;
    }
    let run = |i: usize| -> Option<(usize, u32)> {
        let at = stsc.start + 16 + 12 * i;
        Some((be32(moov, at)? as usize, be32(moov, at + 4)?))
    };
    let mut chunks = Vec::with_capacity(count);
    for i in 0..runs {
        let (first, filled) = run(i)?;
        let next = if i + 1 < runs {
            run(i + 1)?.0
        } else {
            count + 1
        };
        if first != chunks.len() + 1 || next <= first || next > count + 1 {
            return None;
        }
        chunks.resize(next - 1, filled);
    }
    let track = Track {
        frame_length: frame_length as usize,
        bits,
        channels,
        rate: be32(c, 20)?,
        cookie,
        bitrate,
        sizes: stsz.start + 20,
        offsets: offsets.start + 16,
        wide,
        chunks,
    };
    (track.chunks.len() == count && track.packets() == packets).then_some(track)
}

/// Take the ReplayGain items out of `moov/udta/meta/ilst`, which describe
/// the audio before the gain (issue #327).
fn remove_gain_items(moov: &mut Vec<u8>) {
    let Some(chain) = tags::ilst_chain(moov) else {
        return;
    };
    let ilst = chain[3];
    let Some(items) = children(moov, ilst + 8..ilst + tags::box_size(moov, ilst)) else {
        return;
    };
    let gone: Vec<Range<usize>> = items
        .into_iter()
        .filter(|(kind, at)| kind == b"----" && replaygain::is_gain_free_form(&moov[at.clone()]))
        .map(|(_, at)| at)
        .collect();
    let removed: usize = gone.iter().map(Range::len).sum();
    // Every box of the chain encloses the items; patch while the offsets hold.
    for parent in chain {
        let size = (tags::box_size(moov, parent) - removed) as u32;
        moov[parent..parent + 4].copy_from_slice(&size.to_be_bytes());
    }
    for at in gone.into_iter().rev() {
        moov.drain(at);
    }
}

/// Whether [`apply_gain`] takes this file: an `.m4a` or `.mp4` whose one
/// track is mono or stereo Apple Lossless.
pub(super) fn handles(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("m4a") || e.eq_ignore_ascii_case("mp4"))
        && File::open(path)
            .and_then(|mut f| read(&mut f))
            .is_ok_and(|file| file.is_some_and(|(_, moov)| track(&moov).is_some()))
}

/// What a decode of the audio comes to: enough to tell two decodes apart.
#[derive(Debug, Default, PartialEq)]
struct Audio {
    packets: usize,
    frames: u64,
    hash: u64,
}

impl Audio {
    fn add(&mut self, samples: &[i32], channels: usize) {
        self.packets += 1;
        self.frames += (samples.len() / channels) as u64;
        // FNV-1a over the samples.
        self.hash = samples.iter().fold(self.hash, |h, &s| {
            (h ^ u64::from(s as u32)).wrapping_mul(0x100_0000_01B3)
        });
    }
}

/// Decode `path` and hand each packet's samples to `sink`, interleaved and
/// right-justified.
fn decode(path: &Path, track: &Track, mut sink: impl FnMut(&[i32]) -> Result<()>) -> Result<()> {
    let source = MediaSourceStream::new(Box::new(File::open(path)?), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("m4a");
    let mut format = symphonia::default::get_probe().probe(
        &hint,
        source,
        FormatOptions::default(),
        MetadataOptions::default(),
    )?;
    let found = format
        .default_track(TrackType::Audio)
        .context("no audio track")?;
    let id = found.id;
    let params = found
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .context("no audio codec parameters")?
        .clone();
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())?;

    let shift = 32 - track.bits;
    let mut decoded: Vec<i32> = Vec::new();
    let mut packets = 0usize;
    while let Some(packet) = format.next_packet()? {
        if packet.track_id != id {
            continue;
        }
        // A packet that does not decode would leave a hole in the new file.
        let buf = decoder
            .decode(&packet)
            .with_context(|| format!("ALAC packet {packets} does not decode"))?;
        let spec = buf.spec();
        ensure!(
            spec.channels().count() == track.channels && spec.rate() == track.rate,
            "the stream is not what its configuration says"
        );
        buf.copy_to_vec_interleaved(&mut decoded);
        // symphonia left-justifies every depth in 32 bits.
        decoded.iter_mut().for_each(|s| *s >>= shift);
        sink(&decoded)?;
        packets += 1;
    }
    Ok(())
}

/// The new packets as they went into `mdat`.
struct Written {
    audio: Audio,
    sizes: Vec<u32>,
    bytes: u64,
}

/// Decode `path` and write every packet, scaled by `gain_db`, to `out`.
fn encode_scaled(
    path: &Path,
    track: &Track,
    gain_db: f64,
    out: &mut impl Write,
) -> Result<Written> {
    let gain = 10f64.powf(gain_db / 20.0);
    let max = (1i64 << (track.bits - 1)) - 1;
    let mut encoder = encoder::Encoder::new(track.bits, track.channels, track.frame_length);
    let mut written = Written {
        audio: Audio::default(),
        sizes: Vec::with_capacity(track.packets()),
        bytes: 0,
    };
    let mut scaled: Vec<i32> = Vec::new();
    let mut packet = Vec::new();
    decode(path, track, |samples| {
        ensure!(
            samples.len() <= track.frame_length * track.channels,
            "a packet is longer than the configuration allows"
        );
        scaled.clear();
        scaled.extend(samples.iter().map(|&s| {
            ((f64::from(s) * gain).round_ties_even() as i64).clamp(-max - 1, max) as i32
        }));
        packet.clear();
        encoder.encode(&scaled, &mut packet);
        out.write_all(&packet)?;
        written.audio.add(&scaled, track.channels);
        written.sizes.push(packet.len() as u32);
        written.bytes += packet.len() as u64;
        Ok(())
    })?;
    Ok(written)
}

/// Write `path` with its gain changed to `temp` and return what its audio
/// should decode to.
fn rewrite(path: &Path, temp: &Path, gain_db: f64) -> Result<(Track, Audio)> {
    let mut source = File::open(path)?;
    let (boxes, mut moov) = read(&mut source)?.context("not an MP4 file baken rewrites")?;
    remove_gain_items(&mut moov);
    let track = track(&moov).context("not one track of mono or stereo Apple Lossless")?;

    let mut out = BufWriter::with_capacity(1 << 20, File::create(temp)?);
    let mut pos = 0u64;
    let mut moov_at = 0;
    let mut mdat = None;
    for b in &boxes {
        match &b.kind {
            b"moov" => {
                moov_at = pos;
                out.write_all(&moov)?;
                pos += moov.len() as u64;
            }
            // The first `mdat` takes every packet; a second one held only
            // what the tables no longer point at.
            b"mdat" if mdat.is_none() => {
                out.write_all(&[0; 16][..b.header as usize])?;
                let written = encode_scaled(path, &track, gain_db, &mut out)?;
                let size = b.header + written.bytes;
                mdat = Some((pos, b.header, written));
                pos += size;
            }
            b"mdat" => {}
            _ => {
                source.seek(SeekFrom::Start(b.pos))?;
                io::copy(&mut (&mut source).take(b.size), &mut out)?;
                pos += b.size;
            }
        }
    }
    let (mdat_at, header, written) = mdat.expect("read() saw an mdat");
    ensure!(
        written.audio.packets == track.packets(),
        "decoded {} packets where the sample table lists {}",
        written.audio.packets,
        track.packets()
    );

    // The tables for the packets as they now lie.
    let mut at = mdat_at + header;
    let mut sizes = written.sizes.iter();
    for (i, &filled) in track.chunks.iter().enumerate() {
        if track.wide {
            let field = track.offsets + 8 * i;
            moov[field..field + 8].copy_from_slice(&at.to_be_bytes());
        } else {
            let offset = u32::try_from(at).context("the file grows past 4 GB")?;
            let field = track.offsets + 4 * i;
            moov[field..field + 4].copy_from_slice(&offset.to_be_bytes());
        }
        at += sizes
            .by_ref()
            .take(filled as usize)
            .map(|&s| u64::from(s))
            .sum::<u64>();
    }
    for (i, size) in written.sizes.iter().enumerate() {
        let field = track.sizes + 4 * i;
        moov[field..field + 4].copy_from_slice(&size.to_be_bytes());
    }
    let largest = written.sizes.iter().copied().max().unwrap_or(0);
    let bitrate = (written.bytes * 8)
        .checked_mul(u64::from(track.rate))
        .and_then(|bits| bits.checked_div(written.audio.frames))
        .map_or(0, |b| b.min(u64::from(u32::MAX)) as u32);
    moov[track.cookie + 12..track.cookie + 16].copy_from_slice(&largest.to_be_bytes());
    moov[track.cookie + 16..track.cookie + 20].copy_from_slice(&bitrate.to_be_bytes());
    if let Some(field) = track.bitrate {
        moov[field..field + 4].copy_from_slice(&bitrate.to_be_bytes());
    }

    let mut file = out.into_inner().map_err(io::IntoInnerError::into_error)?;
    file.seek(SeekFrom::Start(moov_at))?;
    file.write_all(&moov)?;
    file.seek(SeekFrom::Start(mdat_at))?;
    let size = header + written.bytes;
    if header == 16 {
        file.write_all(&[0, 0, 0, 1])?;
        file.write_all(b"mdat")?;
        file.write_all(&size.to_be_bytes())?;
    } else {
        let size = u32::try_from(size).context("the audio grows past 4 GB")?;
        file.write_all(&size.to_be_bytes())?;
        file.write_all(b"mdat")?;
    }
    Ok((track, written.audio))
}

/// Apply `gain_db` to the Apple Lossless file at `path`, which [`handles`]
/// accepted, through a sibling temp file that then takes its place and its
/// permissions (issue #328).
pub(super) fn apply_gain(path: &Path, gain_db: f64) -> Result<()> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("m4a");
    let temp = crate::fsname::native(&path.with_extension(format!("tmp.{ext}")));
    let write = || -> Result<()> {
        let (track, meant) = rewrite(path, &temp, gain_db)?;
        let mut found = Audio::default();
        decode(&temp, &track, |samples| {
            found.add(samples, track.channels);
            Ok(())
        })
        .context("the new file does not decode")?;
        ensure!(
            found == meant,
            "the new file does not decode to the audio that was written"
        );
        fs::set_permissions(&temp, fs::metadata(path)?.permissions())?;
        crate::fsname::replace(&temp, path)?;
        Ok(())
    };
    write()
        .inspect_err(|_| {
            let _ = fs::remove_file(&temp);
        })
        .with_context(|| format!("Failed to apply gain to {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("baken-alac-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A deterministic noise source, so no test depends on a crate for it.
    struct Noise(u64);

    impl Noise {
        fn next(&mut self, amplitude: i64) -> i64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) as i64 % (2 * amplitude + 1)) - amplitude
        }
    }

    /// Interleaved test audio: a sine on every channel, phase-shifted per
    /// channel, plus noise, inside `bits`.
    fn music(frames: usize, channels: usize, bits: u32) -> Vec<i32> {
        let full = (1i64 << (bits - 1)) - 1;
        let mut noise = Noise(u64::from(bits) * 31 + channels as u64);
        (0..frames * channels)
            .map(|i| {
                let (t, c) = ((i / channels) as f64, (i % channels) as f64);
                let v = 0.6 * (2.0 * std::f64::consts::PI * 440.0 * t / 44100.0 + c).sin();
                let s = (v * full as f64) as i64 + noise.next((full / 50).max(1));
                s.clamp(-full - 1, full) as i32
            })
            .collect()
    }

    fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    fn be(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_be_bytes()).collect()
    }

    /// A free-form `----` item as iTunes writes it.
    fn free_form(name: &str, value: &str) -> Vec<u8> {
        let body = [
            mp4_box(b"mean", b"\0\0\0\0com.apple.iTunes"),
            mp4_box(b"name", &[&[0u8; 4][..], name.as_bytes()].concat()),
            mp4_box(b"data", &[&be(&[1, 0])[..], value.as_bytes()].concat()),
        ]
        .concat();
        mp4_box(b"----", &body)
    }

    fn text_item(kind: &[u8; 4], value: &[u8], flag: u32) -> Vec<u8> {
        mp4_box(
            kind,
            &mp4_box(b"data", &[&be(&[flag, 0])[..], value].concat()),
        )
    }

    #[derive(Clone, Copy)]
    struct Shape {
        bits: u32,
        channels: usize,
        rate: u32,
        frame_length: usize,
        /// `moov` before `mdat`, as iTunes writes it; after it, as ffmpeg does.
        moov_first: bool,
        /// Packets in a chunk.
        per_chunk: usize,
        wide: bool,
        btrt: bool,
    }

    impl Shape {
        fn new(bits: u32, channels: usize) -> Self {
            Self {
                bits,
                channels,
                rate: 44100,
                frame_length: 4096,
                moov_first: false,
                per_chunk: 3,
                wide: false,
                btrt: false,
            }
        }
    }

    /// The `stsd` entry of an ALAC track; `kind` is `alac` unless a test
    /// wants another codec.
    fn sample_entry(shape: Shape, kind: &[u8; 4]) -> Vec<u8> {
        let mut cookie = be(&[shape.frame_length as u32]);
        cookie.extend_from_slice(&[
            0,
            shape.bits as u8,
            40,
            10,
            14,
            shape.channels as u8,
            0,
            255,
        ]);
        cookie.extend_from_slice(&be(&[0, 0, shape.rate]));
        let mut entry = vec![0u8; 6];
        entry.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
        entry.extend_from_slice(&[0, shape.channels as u8, 0, 16, 0, 0, 0, 0]);
        entry.extend_from_slice(&be(&[shape.rate << 16]));
        entry.extend_from_slice(&mp4_box(b"alac", &[&[0u8; 4][..], &cookie].concat()));
        if shape.btrt {
            entry.extend_from_slice(&mp4_box(b"btrt", &be(&[1, 2, 3])));
        }
        mp4_box(kind, &entry)
    }

    /// An `.m4a` around `packets`, which hold `counts` samples each.
    fn m4a(shape: Shape, packets: &[Vec<u8>], counts: &[usize], items: &[Vec<u8>]) -> Vec<u8> {
        let total: usize = counts.iter().sum();
        let matrix = be(&[0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000]);
        let mvhd = [
            be(&[0, 0, 0, shape.rate, total as u32, 0x10000]),
            vec![1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            matrix.clone(),
            be(&[0, 0, 0, 0, 0, 0, 2]),
        ]
        .concat();
        let tkhd = [
            be(&[7, 0, 0, 1, 0, total as u32, 0, 0, 0]),
            vec![1, 0, 0, 0],
            matrix,
            be(&[0, 0]),
        ]
        .concat();
        let mdhd = [
            be(&[0, 0, 0, shape.rate, total as u32]),
            vec![0x55, 0xC4, 0, 0],
        ]
        .concat();
        let hdlr = |kind: &[u8; 4]| mp4_box(b"hdlr", &[&be(&[0, 0])[..], kind, &[0; 13]].concat());

        let mut stts = Vec::new();
        for &n in counts {
            match stts.last_mut() {
                Some((run, delta)) if *delta == n as u32 => *run += 1,
                _ => stts.push((1u32, n as u32)),
            }
        }
        let stts: Vec<u32> = stts.iter().flat_map(|&(run, delta)| [run, delta]).collect();
        let chunks: Vec<&[Vec<u8>]> = packets.chunks(shape.per_chunk).collect();
        let mut stsc = vec![1, shape.per_chunk.min(packets.len()) as u32, 1];
        let last = chunks.last().map_or(0, |c| c.len());
        if chunks.len() > 1 && last != shape.per_chunk {
            stsc.extend_from_slice(&[chunks.len() as u32, last as u32, 1]);
        }
        let sizes: Vec<u32> = packets.iter().map(|p| p.len() as u32).collect();
        let stsd = [be(&[0, 1]), sample_entry(shape, b"alac")].concat();

        let moov = |first_chunk: u64| {
            let mut at = first_chunk;
            let mut offsets = be(&[0, chunks.len() as u32]);
            for chunk in &chunks {
                if shape.wide {
                    offsets.extend_from_slice(&at.to_be_bytes());
                } else {
                    offsets.extend_from_slice(&(at as u32).to_be_bytes());
                }
                at += chunk.iter().map(|p| p.len() as u64).sum::<u64>();
            }
            let stbl = [
                mp4_box(b"stsd", &stsd),
                mp4_box(
                    b"stts",
                    &[be(&[0, stts.len() as u32 / 2]), be(&stts)].concat(),
                ),
                mp4_box(
                    b"stsc",
                    &[be(&[0, stsc.len() as u32 / 3]), be(&stsc)].concat(),
                ),
                mp4_box(
                    b"stsz",
                    &[be(&[0, 0, sizes.len() as u32]), be(&sizes)].concat(),
                ),
                mp4_box(if shape.wide { b"co64" } else { b"stco" }, &offsets),
            ]
            .concat();
            let dref = mp4_box(
                b"dref",
                &[be(&[0, 1]), mp4_box(b"url ", &be(&[1]))].concat(),
            );
            let minf = [
                mp4_box(b"smhd", &be(&[0, 0])),
                mp4_box(b"dinf", &dref),
                mp4_box(b"stbl", &stbl),
            ]
            .concat();
            let mdia = [
                mp4_box(b"mdhd", &mdhd),
                hdlr(b"soun"),
                mp4_box(b"minf", &minf),
            ]
            .concat();
            let trak = [mp4_box(b"tkhd", &tkhd), mp4_box(b"mdia", &mdia)].concat();
            let meta = [be(&[0]), hdlr(b"mdir"), mp4_box(b"ilst", &items.concat())].concat();
            let udta = mp4_box(b"meta", &meta);
            mp4_box(
                b"moov",
                &[
                    mp4_box(b"mvhd", &mvhd),
                    mp4_box(b"trak", &trak),
                    mp4_box(b"udta", &udta),
                ]
                .concat(),
            )
        };
        let ftyp = mp4_box(b"ftyp", b"M4A \0\0\0\0M4A mp42isom");
        let mdat = mp4_box(b"mdat", &packets.concat());
        if shape.moov_first {
            let pad = mp4_box(b"free", &[0; 40]);
            let before = ftyp.len() + moov(0).len() + pad.len() + 8;
            [ftyp, moov(before as u64), pad, mdat].concat()
        } else {
            let pad = mp4_box(b"free", &[]);
            let before = ftyp.len() + pad.len() + 8;
            [ftyp, pad, mdat, moov(before as u64)].concat()
        }
    }

    /// `samples` encoded and wrapped as a file.
    fn file(shape: Shape, samples: &[i32], items: &[Vec<u8>]) -> Vec<u8> {
        let mut encoder = encoder::Encoder::new(shape.bits, shape.channels, shape.frame_length);
        let mut packets = Vec::new();
        let mut counts = Vec::new();
        for piece in samples.chunks(shape.frame_length * shape.channels) {
            let mut packet = Vec::new();
            encoder.encode(piece, &mut packet);
            packets.push(packet);
            counts.push(piece.len() / shape.channels);
        }
        m4a(shape, &packets, &counts, items)
    }

    fn track_of(path: &Path) -> (Vec<u8>, Track) {
        let (_, moov) = read(&mut File::open(path).unwrap()).unwrap().unwrap();
        let track = track(&moov).unwrap();
        (moov, track)
    }

    fn decoded(path: &Path) -> Vec<i32> {
        let (_, track) = track_of(path);
        let mut out = Vec::new();
        decode(path, &track, |samples| {
            out.extend_from_slice(samples);
            Ok(())
        })
        .unwrap();
        out
    }

    fn round_trip(dir: &Path, shape: Shape, samples: &[i32]) -> usize {
        let path = dir.join("round.m4a");
        let bytes = file(shape, samples, &[]);
        fs::write(&path, &bytes).unwrap();
        let what = format!(
            "{} ch, {} bit, {} samples",
            shape.channels,
            shape.bits,
            samples.len()
        );
        assert!(handles(&path), "{what}");
        assert!(decoded(&path) == samples, "{what}: samples differ");
        bytes.len()
    }

    #[test]
    fn every_depth_and_length_comes_back_exactly() {
        let dir = scratch("depths");
        for bits in [16, 20, 24, 32] {
            for channels in [1, 2] {
                for frames in [1, 2, 5, 9, 33, 4095, 4096, 4097, 3 * 4096 + 17] {
                    let shape = Shape::new(bits, channels);
                    round_trip(&dir, shape, &music(frames, channels, bits));
                }
            }
        }
        // Another packet length than the usual one.
        let shape = Shape {
            frame_length: 1000,
            ..Shape::new(24, 2)
        };
        round_trip(&dir, shape, &music(4321, 2, 24));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn silence_noise_and_full_scale_come_back_exactly() {
        let dir = scratch("signals");
        let mut noise = Noise(7);
        for bits in [16, 20, 24, 32] {
            let full = (1i64 << (bits - 1)) - 1;
            let frames = 2 * 4096 + 100;
            let silence = vec![0i32; frames * 2];
            let white: Vec<i32> = (0..frames * 2).map(|_| noise.next(full) as i32).collect();
            let square: Vec<i32> = (0..frames * 2)
                .map(|i| {
                    if (i / 2 / 37) % 2 == 0 {
                        full as i32
                    } else {
                        (-full - 1) as i32
                    }
                })
                .collect();
            let mono = music(frames, 1, bits);
            let same: Vec<i32> = mono.iter().flat_map(|&s| [s, s]).collect();
            let opposite: Vec<i32> = mono.iter().flat_map(|&s| [s, -s - 1]).collect();
            // A quiet passage with stretches of digital silence in it.
            let sparse: Vec<i32> = (0..frames * 2)
                .map(|i| {
                    if (i / 500) % 3 == 0 {
                        noise.next(3) as i32
                    } else {
                        0
                    }
                })
                .collect();
            let shape = Shape::new(bits, 2);
            let raw = frames * 2 * bits as usize / 8;
            let empty = file(shape, &[], &[]).len();
            // The low byte of 24 bits and the low two of 32 are stored as
            // they are, silence or not.
            let tails = frames * 2 * (bits as usize).saturating_sub(16).div_ceil(8);
            let quiet = round_trip(&dir, shape, &silence);
            assert!(quiet < empty + tails + 300, "{bits}: {quiet}");
            // Noise at full scale does not compress, and is stored as it is.
            let stored = round_trip(&dir, shape, &white);
            assert!((raw..raw + 2000).contains(&stored), "{bits}: {stored}");
            for samples in [square, same, opposite, sparse] {
                round_trip(&dir, shape, &samples);
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn music_compresses() {
        let dir = scratch("ratio");
        let samples = music(10 * 4096, 2, 16);
        let size = round_trip(&dir, Shape::new(16, 2), &samples);
        // A sine with noise 34 dB down: the noise alone takes about 11 bits.
        assert!(size < samples.len() * 2 * 3 / 4, "{size} bytes");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The boxes inside `ilst`, by type.
    fn items_of(moov: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
        let [.., ilst] = tags::ilst_chain(moov).unwrap();
        children(moov, ilst + 8..ilst + tags::box_size(moov, ilst))
            .unwrap()
            .into_iter()
            .map(|(kind, at)| (kind, moov[at].to_vec()))
            .collect()
    }

    fn table(moov: &[u8], kind: &[u8; 4]) -> Vec<u8> {
        let at = moov.windows(4).position(|w| w == kind).unwrap() - 4;
        moov[at..at + tags::box_size(moov, at)].to_vec()
    }

    #[test]
    fn gain_rewrites_the_audio_and_its_tables_and_nothing_else() {
        let dir = scratch("gain");
        let items = [
            text_item(b"\xA9nam", b"Bake'n Deck", 1),
            free_form("replaygain_track_gain", "-3.00 dB"),
            text_item(b"covr", &[0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3], 13),
            free_form("MOOD", "warm"),
            free_form("R128_TRACK_GAIN", "12"),
            free_form("REPLAYGAIN_ALBUM_PEAK", "0.9"),
        ];
        let shapes = [
            Shape::new(16, 2),
            Shape {
                moov_first: true,
                btrt: true,
                ..Shape::new(24, 2)
            },
            Shape {
                wide: true,
                per_chunk: 1,
                ..Shape::new(32, 2)
            },
            Shape {
                moov_first: true,
                rate: 96000,
                per_chunk: 100,
                ..Shape::new(20, 1)
            },
        ];
        for shape in shapes {
            let what = format!("{} bit, {} ch", shape.bits, shape.channels);
            let path = dir.join("tagged.m4a");
            let samples = music(5 * 4096 + 5, shape.channels, shape.bits);
            let before = file(shape, &samples, &items);
            fs::write(&path, &before).unwrap();
            let (moov_before, _) = track_of(&path);

            apply_gain(&path, -6.0).unwrap();
            let after = fs::read(&path).unwrap();
            let gain = 10f64.powf(-6.0 / 20.0);
            let expected: Vec<i32> = samples
                .iter()
                .map(|&s| (f64::from(s) * gain).round_ties_even() as i32)
                .collect();
            assert!(decoded(&path) == expected, "{what}");

            // The same boxes in the same order.
            let kinds = |bytes: &[u8]| -> Vec<[u8; 4]> {
                children(bytes, 0..bytes.len())
                    .unwrap()
                    .into_iter()
                    .map(|(kind, _)| kind)
                    .collect()
            };
            assert_eq!(kinds(&after), kinds(&before), "{what}");
            assert_eq!(&after[..28], &before[..28], "{what}: ftyp");

            let (moov, track) = track_of(&path);
            let kept = [&items[0], &items[2], &items[3]];
            let found = items_of(&moov);
            assert_eq!(found.len(), kept.len(), "{what}");
            for ((_, item), kept) in found.iter().zip(kept) {
                assert_eq!(item, kept, "{what}");
            }
            for kind in [b"mvhd", b"tkhd", b"mdhd", b"stts", b"stsc"] {
                assert_eq!(table(&moov, kind), table(&moov_before, kind), "{what}");
            }

            // Sizes and offsets are those of the packets in `mdat`.
            let top = top_boxes(&mut File::open(&path).unwrap()).unwrap().unwrap();
            let mdat = top.iter().find(|b| &b.kind == b"mdat").unwrap();
            let sizes: Vec<u32> = (0..track.packets())
                .map(|i| be32(&moov, track.sizes + 4 * i).unwrap())
                .collect();
            let total: u64 = sizes.iter().map(|&s| u64::from(s)).sum();
            assert_eq!(total + 8, mdat.size, "{what}");
            let mut at = mdat.pos + 8;
            let mut next = sizes.iter();
            for (i, &filled) in track.chunks.iter().enumerate() {
                let offset = if track.wide {
                    let field = track.offsets + 8 * i;
                    u64::from_be_bytes(moov[field..field + 8].try_into().unwrap())
                } else {
                    u64::from(be32(&moov, track.offsets + 4 * i).unwrap())
                };
                assert_eq!(offset, at, "{what}: chunk {i}");
                at += next
                    .by_ref()
                    .take(filled as usize)
                    .map(|&s| u64::from(s))
                    .sum::<u64>();
            }
            let largest = *sizes.iter().max().unwrap();
            let bitrate = (total * 8 * u64::from(shape.rate) / (5 * 4096 + 5)) as u32;
            assert_eq!(be32(&moov, track.cookie + 12), Some(largest), "{what}");
            assert_eq!(be32(&moov, track.cookie + 16), Some(bitrate), "{what}");
            assert_eq!(
                track.bitrate.map(|at| be32(&moov, at).unwrap()),
                shape.btrt.then_some(bitrate),
                "{what}"
            );
            assert!(!dir.join("tagged.tmp.m4a").exists());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn raising_a_loud_file_stops_at_full_scale() {
        let dir = scratch("clamp");
        let path = dir.join("loud.m4a");
        let samples = music(4096 + 9, 2, 16);
        fs::write(&path, file(Shape::new(16, 2), &samples, &[])).unwrap();
        apply_gain(&path, 12.0).unwrap();
        let out = decoded(&path);
        assert_eq!(out.len(), samples.len());
        assert!(out.iter().all(|s| (-32768..=32767).contains(s)));
        assert!(out.contains(&32767) && out.contains(&-32768));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn other_files_are_not_taken() {
        let dir = scratch("other");
        let samples = music(3 * 4096, 2, 16);
        let shape = Shape::new(16, 2);
        let good = file(shape, &samples, &[]);
        let write = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            fs::write(&path, bytes).unwrap();
            path
        };
        assert!(handles(&write("good.m4a", &good)));
        assert!(handles(&write("good.MP4", &good)));
        assert!(!handles(&write("good.aac", &good)));
        assert!(!handles(&write("garbage.m4a", b"RIFF\0\0\0\0WAVE")));
        assert!(!handles(&write("cut.m4a", &good[..good.len() - 5])));

        // AAC, a second track, six channels, other Golomb parameters,
        // fragments.
        let replace = |from: &[u8], to: &[u8]| {
            let at = good.windows(from.len()).position(|w| w == from).unwrap();
            let mut bytes = good.clone();
            bytes[at..at + to.len()].copy_from_slice(to);
            bytes
        };
        let entry = sample_entry(shape, b"alac");
        assert!(!handles(&write(
            "aac.m4a",
            &replace(&entry[..8], &sample_entry(shape, b"mp4a")[..8])
        )));
        assert!(!handles(&write("two.m4a", &replace(b"udta", b"trak"))));
        assert!(!handles(&write(
            "six.m4a",
            &replace(&[40, 10, 14, 2], &[40, 10, 14, 6])
        )));
        assert!(!handles(&write(
            "golomb.m4a",
            &replace(&[40, 10, 14, 2], &[40, 10, 13, 2])
        )));
        assert!(!handles(&write(
            "fragments.m4a",
            &replace(b"free", b"moof")
        )));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A file whose audio the verify pass cannot confirm is left as it was.
    #[test]
    fn a_packet_that_does_not_decode_fails_the_file_and_leaves_it() {
        let dir = scratch("broken");
        let path = dir.join("broken.m4a");
        let mut bytes = file(Shape::new(16, 2), &music(3 * 4096, 2, 16), &[]);
        // The unused header bits of the second packet, which must be zero.
        fs::write(&path, &bytes).unwrap();
        let (moov, track) = track_of(&path);
        let first = be32(&moov, track.sizes).unwrap() as usize;
        let mdat = bytes.windows(4).position(|w| w == b"mdat").unwrap() + 4;
        bytes[mdat + first + 1] = 0xFF;
        fs::write(&path, &bytes).unwrap();
        assert!(apply_gain(&path, -3.0).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(!dir.join("broken.tmp.m4a").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
