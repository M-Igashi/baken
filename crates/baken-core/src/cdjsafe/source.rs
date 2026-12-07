//! What a source file is, read from its own headers instead of ffprobe
//! (issue #414): container, codec, AAC profile, sample rate, bit depth,
//! channels, and bitrate.
//!
//! The values are the ones ffprobe gave, so `cdjsafe --check`, `convert`, and
//! `expressport --cdjsafe` decide exactly as before: the same codec names
//! (`pcm_s24le`, `alac`, `mp2`), the same container names (`mov,mp4,m4a,3gp,3g2,mj2`
//! for every MP4), the rate an AAC decoder puts out (twice the core rate with
//! SBR), and the bitrate ffprobe computed: an MP4 track's sample sizes over its
//! duration, an MP3's `Xing` or `VBRI` byte count over its frames, the frame
//! bitrate of a CBR MP3. Where ffprobe only estimated (a raw ADTS stream, a VBR
//! MP3 without a header), the average over every frame is taken instead.

use anyhow::{anyhow, bail, Context, Result};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use super::transcode::{SAFE_BITRATE_KBPS, SAFE_SAMPLE_RATE};

/// The container name ffprobe gives every MP4 flavour.
const MP4: &str = "mov,mp4,m4a,3gp,3g2,mj2";

#[derive(Debug, Clone, PartialEq)]
pub struct SourceInfo {
    /// ffprobe's container name: `mp3`, `aac` (raw ADTS), `wav`, `aiff`,
    /// `flac`, `ogg`, or `mov,mp4,m4a,3gp,3g2,mj2` for every MP4 flavour.
    pub container: String,
    /// ffprobe's codec name: `mp3`, `mp2`, `aac`, `alac`, `flac`,
    /// `pcm_s16le`, `pcm_f32be`, `vorbis`, `opus`…
    pub codec: String,
    /// The sample entry fourcc of an MP4 (`mp4a`, `alac`, `drms` for
    /// FairPlay) and the compression type of an AIFF-C; empty otherwise.
    pub codec_tag: String,
    /// The AAC profile: `LC`, `HE-AAC`, `HE-AACv2`, `Main`, `LTP`…
    pub profile: Option<String>,
    pub sample_rate: u32,
    pub bitrate_kbps: Option<u32>,
    /// Bits per sample of PCM, FLAC and ALAC; `None` for lossy codecs.
    pub bit_depth: Option<u32>,
    pub channels: u32,
}

impl SourceInfo {
    /// Lossy sources take a generation-loss hit when re-encoded; surfaced in
    /// the run report so the DJ can refresh them from lossless masters.
    pub fn is_lossy(&self) -> bool {
        matches!(self.codec.as_str(), "mp3" | "aac")
    }

    /// Already exactly the safe profile — copy byte-identically instead of
    /// re-encoding. A byte copy also preserves the source's LAME/Xing header,
    /// so cue alignment is untouched.
    pub fn is_compatible_mp3(&self) -> bool {
        self.codec == "mp3"
            && self.sample_rate == SAFE_SAMPLE_RATE
            && self.bitrate_kbps == Some(SAFE_BITRATE_KBPS)
    }
}

/// The head of a file matches no audio format baken reads. On the owner's
/// library every such file was damaged (zeros or noise where the audio
/// should be, issue #417).
#[derive(Debug, thiserror::Error)]
#[error("not an audio format baken recognises")]
pub(crate) struct Unrecognised;

/// Whether `probe` failed because it did not recognise the format at all,
/// rather than on a damaged file of a format it knows.
pub(crate) fn unrecognised(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<Unrecognised>())
}

/// Top-level MP4 boxes a file may open with; `moov` is searched for after
/// them.
const MP4_FIRST_BOXES: [&[u8]; 9] = [
    b"ftyp", b"moov", b"free", b"skip", b"wide", b"mdat", b"styp", b"sidx", b"moof",
];

/// Containers baken does not read but ffmpeg may, told by their first
/// bytes, so that such a file under an audio extension is not taken for
/// damaged data (issue #417).
const FOREIGN: [(&[u8], &str); 7] = [
    (b"\x1A\x45\xDF\xA3", "Matroska or WebM"),
    (b"\x30\x26\xB2\x75\x8E\x66\xCF\x11", "ASF (WMA)"),
    (b"caff", "Core Audio Format"),
    (b"wvpk", "WavPack"),
    (b"MAC ", "Monkey's Audio"),
    (b"TTA1", "TTA"),
    (b".snd", "Sun AU"),
];

/// Describe the audio file at `path` from its headers.
pub fn probe(path: &Path) -> Result<SourceInfo> {
    let mut file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let size = file.metadata()?.len();
    let head = read_at(&mut file, 0, 64)?;
    if let Some((_, name)) = FOREIGN.iter().find(|(magic, _)| head.starts_with(magic)) {
        return Err(anyhow!("a {name} file, which baken does not read"))
            .with_context(|| format!("could not read {}", path.display()));
    }
    let info = match head.get(..4) {
        Some(b"RIFF" | b"RF64" | b"BW64") if head.get(8..12) == Some(b"WAVE") => {
            wav(&mut file, size)
        }
        Some(b"FORM") if matches!(head.get(8..12), Some(b"AIFF" | b"AIFC")) => {
            aiff(&mut file, size, &head[8..12] == b"AIFC")
        }
        Some(b"OggS") => ogg(&mut file, size),
        Some(b"RIFF" | b"FORM") => Err(anyhow!(
            "a {} file of a kind baken does not read",
            String::from_utf8_lossy(&head[..4])
        )),
        _ if head.get(4..8).is_some_and(|b| MP4_FIRST_BOXES.contains(&b)) => {
            mp4(&mut file, size, path)
        }
        _ => {
            // FLAC, ADTS and MPEG audio may all sit behind an ID3v2 tag.
            let start = id3v2_len(&head);
            let at = read_at(&mut file, start, 4)?;
            match at.as_slice() {
                [b'f', b'L', b'a', b'C'] => flac(&mut file, start, size),
                [0xFF, b, ..] if b & 0xF6 == 0xF0 => adts(&mut file, start, size, path),
                // MPEG audio, searched for past anything between the tag and
                // the first frame (an ID3v1 block, padding), as ffprobe does.
                _ => mpeg(&mut file, start, size).map_err(|_| Unrecognised.into()),
            }
        }
    };
    info.with_context(|| format!("could not read {}", path.display()))
}

/// Up to `len` bytes of `file` from `at`.
fn read_at(file: &mut File, at: u64, len: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(len);
    file.seek(SeekFrom::Start(at))?;
    file.take(len as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn le16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Length of the ID3v2 tag `head` starts with, footer included; 0 without one.
fn id3v2_len(head: &[u8]) -> u64 {
    if head.len() < 10 || &head[..3] != b"ID3" || head[6..10].iter().any(|b| b & 0x80 != 0) {
        return 0;
    }
    let size = head[6..10]
        .iter()
        .fold(0u64, |acc, &b| (acc << 7) | u64::from(b));
    10 + size + if head[5] & 0x10 != 0 { 10 } else { 0 }
}

/// kbps the way the old ffprobe reading rounded bits per second.
fn kbps(bps: u64) -> u32 {
    ((bps + 500) / 1000) as u32
}

// ------------------------------------------------------------- WAV, AIFF ---

/// The chunks of a RIFF or FORM file: id, payload start and length.
fn chunks(file: &mut File, size: u64, big_endian: bool) -> Result<Vec<([u8; 4], u64, u64)>> {
    let mut out = Vec::new();
    let mut pos = 12;
    while pos + 8 <= size {
        let h = read_at(file, pos, 8)?;
        let id: [u8; 4] = h[..4].try_into()?;
        let len = u64::from(if big_endian { be32(&h, 4) } else { le32(&h, 4) }.unwrap_or(0));
        let len = len.min(size - pos - 8);
        out.push((id, pos + 8, len));
        pos += 8 + len + (len & 1);
    }
    Ok(out)
}

fn chunk(file: &mut File, table: &[([u8; 4], u64, u64)], id: &[u8; 4]) -> Result<Vec<u8>> {
    let &(_, start, len) = table
        .iter()
        .find(|c| &c.0 == id)
        .ok_or_else(|| anyhow!("no `{}` chunk", String::from_utf8_lossy(id)))?;
    read_at(file, start, len.min(4096) as usize)
}

/// ffprobe's name for a PCM codec.
fn pcm(bits: u32, float: bool, big_endian: bool, unsigned_8: bool) -> String {
    let bytes = bits.div_ceil(8) * 8;
    let end = if big_endian { "be" } else { "le" };
    match (float, bytes) {
        (false, 8) if unsigned_8 => "pcm_u8".into(),
        (false, 8) => "pcm_s8".into(),
        (true, b) => format!("pcm_f{b}{end}"),
        (false, b) => format!("pcm_s{b}{end}"),
    }
}

fn wav(file: &mut File, size: u64) -> Result<SourceInfo> {
    let table = chunks(file, size, false)?;
    let fmt = chunk(file, &table, b"fmt ")?;
    let field = |at| le16(&fmt, at).map(u32::from).context("short `fmt ` chunk");
    let mut tag = field(0)?;
    let channels = field(2)?;
    let sample_rate = le32(&fmt, 4).context("short `fmt ` chunk")?;
    let byte_rate = le32(&fmt, 8).context("short `fmt ` chunk")?;
    let mut bits = field(14)?;
    if tag == u32::from(super::header::WAVE_FORMAT_EXTENSIBLE) {
        if let (Some(valid), Some(sub)) = (le16(&fmt, 18), le16(&fmt, 24)) {
            if valid > 0 {
                bits = u32::from(valid);
            }
            tag = u32::from(sub);
        }
    }
    let container_bits = match field(12)? {
        align if channels > 0 && align > 0 => align / channels * 8,
        _ => bits,
    };
    let codec = match tag {
        1 => pcm(container_bits, false, false, true),
        3 => pcm(container_bits, true, false, false),
        2 => "adpcm_ms".into(),
        6 => "pcm_alaw".into(),
        7 => "pcm_mulaw".into(),
        0x11 => "adpcm_ima_wav".into(),
        0x50 => "mp2".into(),
        0x55 => "mp3".into(),
        other => format!("unknown (0x{other:04x})"),
    };
    Ok(SourceInfo {
        container: "wav".into(),
        codec,
        codec_tag: String::new(),
        profile: None,
        sample_rate,
        bitrate_kbps: Some(kbps(u64::from(byte_rate) * 8)),
        bit_depth: (bits > 0).then_some(bits),
        channels,
    })
}

/// An 80-bit IEEE extended float, as AIFF stores its sample rate.
fn extended(b: &[u8]) -> Option<f64> {
    let exp = i32::from(be16(b, 0)? & 0x7FFF);
    let mantissa = u64::from_be_bytes(b.get(2..10)?.try_into().ok()?);
    (exp != 0 || mantissa != 0)
        .then(|| mantissa as f64 * 2f64.powi(exp - 16383 - 63))
        .or(Some(0.0))
}

fn aiff(file: &mut File, size: u64, aifc: bool) -> Result<SourceInfo> {
    let table = chunks(file, size, true)?;
    let comm = chunk(file, &table, b"COMM")?;
    let channels = u32::from(be16(&comm, 0).context("short `COMM` chunk")?);
    let mut bits = u32::from(be16(&comm, 6).context("short `COMM` chunk")?);
    let sample_rate = extended(comm.get(8..18).context("short `COMM` chunk")?)
        .context("bad sample rate")?
        .round() as u32;
    let compression = if aifc {
        comm.get(18..22)
            .map(|c| String::from_utf8_lossy(c).into_owned())
    } else {
        None
    };
    let codec = match compression.as_deref() {
        None | Some("NONE" | "twos") => pcm(bits, false, true, false),
        Some("sowt") => pcm(bits, false, false, false),
        Some("fl32" | "FL32") => {
            bits = 32;
            pcm(32, true, true, false)
        }
        Some("fl64" | "FL64") => {
            bits = 64;
            pcm(64, true, true, false)
        }
        Some("in24") => {
            bits = 24;
            pcm(24, false, true, false)
        }
        Some("in32") => {
            bits = 32;
            pcm(32, false, true, false)
        }
        Some("raw ") => "pcm_u8".into(),
        Some("alaw" | "ALAW") => "pcm_alaw".into(),
        Some("ulaw" | "ULAW") => "pcm_mulaw".into(),
        Some("ima4") => "adpcm_ima_qt".into(),
        Some(other) => format!("unknown ({})", other.trim_end()),
    };
    Ok(SourceInfo {
        container: "aiff".into(),
        codec,
        codec_tag: compression.unwrap_or_default(),
        profile: None,
        sample_rate,
        bitrate_kbps: Some(kbps(
            u64::from(sample_rate) * u64::from(channels) * u64::from(bits),
        )),
        bit_depth: (bits > 0).then_some(bits),
        channels,
    })
}

// ------------------------------------------------------------------ FLAC ---

/// Rate, channels, bits and total samples from a STREAMINFO payload.
fn streaminfo(b: &[u8]) -> Option<(u32, u32, u32, u64)> {
    let x = u64::from_be_bytes(b.get(10..18)?.try_into().ok()?);
    let rate = (x >> 44) as u32;
    let channels = ((x >> 41) & 7) as u32 + 1;
    let bits = ((x >> 36) & 31) as u32 + 1;
    Some((rate, channels, bits, x & 0xF_FFFF_FFFF))
}

/// File size over duration, ffprobe's format-level bitrate.
fn average(size: u64, samples: u64, rate: u32) -> Option<u32> {
    (samples > 0 && rate > 0).then(|| kbps(size * 8 * u64::from(rate) / samples))
}

fn flac(file: &mut File, start: u64, size: u64) -> Result<SourceInfo> {
    let block = read_at(file, start + 4, 4 + 34)?;
    let (sample_rate, channels, bits, samples) =
        streaminfo(block.get(4..).context("no STREAMINFO")?).context("short STREAMINFO")?;
    Ok(SourceInfo {
        container: "flac".into(),
        codec: "flac".into(),
        codec_tag: String::new(),
        profile: None,
        sample_rate,
        bitrate_kbps: average(size, samples, sample_rate),
        bit_depth: Some(bits),
        channels,
    })
}

// ------------------------------------------------------------ MPEG audio ---

/// One MPEG audio frame header.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Frame {
    /// 1, 2 or 3.
    layer: u8,
    /// MPEG-1 (true) or MPEG-2/2.5.
    mpeg1: bool,
    kbps: u32,
    rate: u32,
    channels: u32,
    len: usize,
    samples: u32,
}

fn frame(b: &[u8]) -> Option<Frame> {
    if b.len() < 4 || b[0] != 0xFF || b[1] & 0xE0 != 0xE0 {
        return None;
    }
    let version = (b[1] >> 3) & 3; // 3 = MPEG-1, 2 = MPEG-2, 0 = MPEG-2.5
    let layer = 4 - ((b[1] >> 1) & 3);
    let br_index = usize::from(b[2] >> 4);
    let sr_index = usize::from((b[2] >> 2) & 3);
    if version == 1 || layer == 4 || br_index == 0 || br_index == 15 || sr_index == 3 {
        return None;
    }
    let mpeg1 = version == 3;
    const L1: [u32; 15] = [
        0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
    ];
    const L2: [u32; 15] = [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
    ];
    const L3: [u32; 15] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ];
    const V2L1: [u32; 15] = [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
    ];
    const V2: [u32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    let kbps = match (mpeg1, layer) {
        (true, 1) => L1,
        (true, 2) => L2,
        (true, _) => L3,
        (false, 1) => V2L1,
        (false, _) => V2,
    }[br_index];
    let rate = [44100, 48000, 32000][sr_index]
        >> match version {
            3 => 0,
            2 => 1,
            _ => 2,
        };
    let padding = usize::from((b[2] >> 1) & 1);
    let (len, samples) = match layer {
        1 => (
            (12 * kbps as usize * 1000 / rate as usize + padding) * 4,
            384,
        ),
        2 => (144 * kbps as usize * 1000 / rate as usize + padding, 1152),
        _ if mpeg1 => (144 * kbps as usize * 1000 / rate as usize + padding, 1152),
        _ => (72 * kbps as usize * 1000 / rate as usize + padding, 576),
    };
    Some(Frame {
        layer,
        mpeg1,
        kbps,
        rate,
        channels: if b[3] >> 6 == 3 { 1 } else { 2 },
        len,
        samples,
    })
}

/// Bytes read from the start of an MPEG stream to find its first frame and a
/// header in it.
const MPEG_HEAD: usize = 64 * 1024;

fn mpeg(file: &mut File, start: u64, size: u64) -> Result<SourceInfo> {
    let head = read_at(file, start, MPEG_HEAD)?;
    // The first frame that another frame follows, so a stray sync pattern in
    // padding is not taken for one.
    let first = (0..head.len().saturating_sub(4))
        .find(|&i| {
            frame(&head[i..]).is_some_and(|f| head.get(i + f.len..).and_then(frame).is_some())
        })
        .context("no MPEG audio frames")?;
    let f = frame(&head[first..]).unwrap();
    let codec = match f.layer {
        3 => "mp3",
        2 => "mp2",
        _ => "mp1",
    };
    let bps = match vbr_header(&head[first..], f) {
        Some(Header::Info) => u64::from(next_frame(&head, first, f).unwrap_or(f).kbps) * 1000,
        Some(Header::Counted { frames, bytes }) => {
            let samples = frames * u64::from(f.samples);
            (bytes * 8 * u64::from(f.rate) + samples / 2) / samples.max(1)
        }
        None => {
            // No header: the bitrate when every frame has it, else the
            // average over every frame.
            let stream = read_at(file, start + first as u64, (size - start) as usize)?;
            let (mut frames, mut bytes, mut same) = (0u64, 0u64, true);
            let mut i = 0;
            while let Some(g) = stream.get(i..).and_then(frame) {
                same &= g.kbps == f.kbps;
                frames += 1;
                bytes += g.len as u64;
                i += g.len;
            }
            let samples = frames * u64::from(f.samples);
            match same {
                true => u64::from(f.kbps) * 1000,
                false => (bytes * 8 * u64::from(f.rate) + samples / 2) / samples.max(1),
            }
        }
    };
    Ok(SourceInfo {
        container: "mp3".into(),
        codec: codec.into(),
        codec_tag: String::new(),
        profile: None,
        sample_rate: f.rate,
        bitrate_kbps: Some(kbps(bps)),
        bit_depth: None,
        channels: f.channels,
    })
}

fn next_frame(head: &[u8], at: usize, f: Frame) -> Option<Frame> {
    head.get(at + f.len..).and_then(frame)
}

enum Header {
    /// LAME's and ffmpeg's `Info` tag of a CBR file.
    Info,
    /// A `Xing` or `VBRI` header with the frame and byte counts.
    Counted { frames: u64, bytes: u64 },
}

/// The `Xing`, `Info` or `VBRI` header in the frame at the start of `b`.
fn vbr_header(b: &[u8], f: Frame) -> Option<Header> {
    let side_info = match (f.mpeg1, f.channels == 1) {
        (true, false) => 32,
        (true, true) | (false, false) => 17,
        (false, true) => 9,
    };
    let at = 4 + side_info;
    match b.get(at..at + 4)? {
        b"Info" => Some(Header::Info),
        b"Xing" => {
            let flags = be32(b, at + 4)?;
            (flags & 3 == 3).then(|| Header::Counted {
                frames: u64::from(be32(b, at + 8).unwrap_or(0)),
                bytes: u64::from(be32(b, at + 12).unwrap_or(0)),
            })
        }
        _ if b.get(36..40) == Some(b"VBRI") => Some(Header::Counted {
            bytes: u64::from(be32(b, 46)?),
            frames: u64::from(be32(b, 50)?),
        }),
        _ => None,
    }
}

// ------------------------------------------------------------------- AAC ---

/// ffprobe's name for an AAC audio object type.
fn aac_profile(object_type: u32) -> Option<&'static str> {
    Some(match object_type {
        1 => "Main",
        2 => "LC",
        3 => "SSR",
        4 => "LTP",
        5 => "HE-AAC",
        23 => "LD",
        29 => "HE-AACv2",
        39 => "ELD",
        _ => return None,
    })
}

const AAC_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

/// What an AudioSpecificConfig says.
#[derive(Debug, Default, PartialEq)]
struct Asc {
    object_type: u32,
    rate: u32,
    channels: u32,
    /// SBR signalled, explicitly or by the backward-compatible extension,
    /// with the output rate when it is given.
    sbr: Option<u32>,
    ps: bool,
}

struct Bits<'a> {
    b: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn read(&mut self, n: usize) -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            let byte = *self.b.get(self.pos / 8)?;
            v = (v << 1) | u32::from((byte >> (7 - self.pos % 8)) & 1);
            self.pos += 1;
        }
        Some(v)
    }

    fn left(&self) -> usize {
        (self.b.len() * 8).saturating_sub(self.pos)
    }

    fn object_type(&mut self) -> Option<u32> {
        match self.read(5)? {
            31 => Some(32 + self.read(6)?),
            t => Some(t),
        }
    }

    fn rate(&mut self) -> Option<u32> {
        match self.read(4)? {
            15 => self.read(24),
            i => AAC_RATES.get(i as usize).copied(),
        }
    }
}

fn asc(b: &[u8]) -> Option<Asc> {
    let mut bits = Bits { b, pos: 0 };
    let mut a = Asc {
        object_type: bits.object_type()?,
        rate: bits.rate()?,
        channels: bits.read(4)?,
        ..Asc::default()
    };
    if matches!(a.object_type, 5 | 29) {
        a.ps = a.object_type == 29;
        a.sbr = Some(bits.rate()?);
        a.object_type = bits.object_type()?;
        if a.ps {
            a.object_type = 29;
        } else {
            a.object_type = 5;
        }
    }
    // GASpecificConfig of AAC LC and its kin, then the backward-compatible
    // SBR and PS signalling some encoders append.
    if a.sbr.is_none() && matches!(a.object_type, 1..=4) && a.channels != 0 {
        bits.read(1)?; // frame length
        if bits.read(1)? == 1 {
            bits.read(14)?; // core coder delay
        }
        bits.read(1)?; // extension flag
        if bits.left() >= 16
            && bits.read(11)? == 0x2B7
            && bits.object_type()? == 5
            && bits.read(1)? == 1
        {
            a.sbr = Some(bits.rate()?);
            a.object_type = 5;
            if bits.left() >= 12 && bits.read(11)? == 0x548 && bits.read(1)? == 1 {
                a.ps = true;
                a.object_type = 29;
            }
        }
    }
    Some(a)
}

/// Rate, channels and profile an AAC decoder reports: SBR doubles a core
/// rate of 24 kHz or less, parametric stereo makes stereo of mono.
fn aac_output(a: &Asc, implicit_sbr: bool) -> (u32, u32, Option<String>) {
    let sbr = a.sbr.is_some() || implicit_sbr;
    let rate = match a.sbr {
        Some(rate) if rate > 0 => rate,
        _ if sbr && a.rate <= 24000 => a.rate * 2,
        _ => a.rate,
    };
    let channels = if a.ps { 2 } else { a.channels };
    let object_type = match (a.object_type, implicit_sbr) {
        (2, true) => 5,
        (t, _) => t,
    };
    (rate, channels, aac_profile(object_type).map(Into::into))
}

fn he_aac(path: &Path) -> bool {
    mp3rgain::mp4meta::unsupported_audio_format(path) == Some("HE-AAC")
}

fn adts(file: &mut File, start: u64, size: u64, path: &Path) -> Result<SourceInfo> {
    let stream = read_at(file, start, (size - start) as usize)?;
    let header = |i: usize| -> Option<(usize, usize)> {
        let h = stream.get(i..i + 7)?;
        (h[0] == 0xFF && h[1] & 0xF6 == 0xF0).then(|| {
            let len =
                (usize::from(h[3] & 3) << 11) | (usize::from(h[4]) << 3) | usize::from(h[5] >> 5);
            (len, usize::from(h[6] & 3) + 1)
        })
    };
    let h = stream.get(..7).context("short ADTS header")?;
    let object_type = u32::from(h[2] >> 6) + 1;
    let core_rate = *AAC_RATES
        .get(usize::from((h[2] >> 2) & 15))
        .context("bad ADTS sample rate")?;
    let channels = (u32::from(h[2] & 1) << 2) | u32::from(h[3] >> 6);
    let (mut i, mut blocks, mut bytes) = (0, 0u64, 0u64);
    while let Some((len, raw_blocks)) = header(i).filter(|&(len, _)| len >= 7) {
        blocks += raw_blocks as u64;
        bytes += len as u64;
        i += len;
    }
    let asc = Asc {
        object_type,
        rate: core_rate,
        channels,
        ..Asc::default()
    };
    let (sample_rate, channels, profile) = aac_output(&asc, object_type == 2 && he_aac(path));
    let samples = blocks * 1024;
    Ok(SourceInfo {
        container: "aac".into(),
        codec: "aac".into(),
        codec_tag: String::new(),
        profile,
        sample_rate,
        bitrate_kbps: (samples > 0).then(|| kbps(bytes * 8 * u64::from(core_rate) / samples)),
        bit_depth: None,
        channels,
    })
}

// ------------------------------------------------------------------- MP4 ---

/// The boxes directly inside `b`: type, payload start and end.
fn boxes(b: &[u8]) -> impl Iterator<Item = ([u8; 4], usize, usize)> + '_ {
    let mut pos = 0;
    std::iter::from_fn(move || {
        let size = be32(b, pos)? as usize;
        let kind: [u8; 4] = b.get(pos + 4..pos + 8)?.try_into().ok()?;
        let (header, size) = match size {
            0 => (8, b.len() - pos),
            1 => (
                16,
                u64::from_be_bytes(b.get(pos + 8..pos + 16)?.try_into().ok()?) as usize,
            ),
            n => (8, n),
        };
        if size < header || pos + size > b.len() {
            return None;
        }
        let item = (kind, pos + header, pos + size);
        pos += size;
        Some(item)
    })
}

fn child<'a>(b: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(b).find(|(k, ..)| k == kind).map(|(_, s, e)| &b[s..e])
}

fn path_in<'a>(b: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    path.iter().try_fold(b, |b, kind| child(b, kind))
}

/// The top-level `moov` box, wherever it sits, read whole (kilobytes to a few
/// megabytes of sample tables).
fn moov(file: &mut File, size: u64) -> Result<Vec<u8>> {
    let mut pos = 0;
    while pos + 8 <= size {
        let h = read_at(file, pos, 16)?;
        let mut len = u64::from(be32(&h, 0).unwrap_or(0));
        let mut header = 8;
        if len == 1 {
            len = u64::from_be_bytes(h.get(8..16).context("short box")?.try_into()?);
            header = 16;
        } else if len == 0 {
            len = size - pos;
        }
        if len < header || len > size - pos {
            break;
        }
        if &h[4..8] == b"moov" {
            return read_at(file, pos + header, (len - header) as usize);
        }
        pos += len;
    }
    bail!("no `moov` box")
}

/// The DecoderSpecificInfo (AudioSpecificConfig) in an `esds` payload, with
/// the object type indication.
fn esds_config(esds: &[u8]) -> Option<(u8, &[u8])> {
    // version and flags, then descriptors: tag, a length of up to four
    // bytes, payload.
    let mut pos = 4;
    let mut oti = 0;
    let descriptor = |pos: &mut usize| -> Option<(u8, usize)> {
        let tag = *esds.get(*pos)?;
        *pos += 1;
        let mut len = 0usize;
        for _ in 0..4 {
            let b = *esds.get(*pos)?;
            *pos += 1;
            len = (len << 7) | usize::from(b & 0x7F);
            if b & 0x80 == 0 {
                break;
            }
        }
        Some((tag, len))
    };
    while pos < esds.len() {
        let (tag, len) = descriptor(&mut pos)?;
        match tag {
            // ES_Descriptor: id, flags, and what the flags add.
            3 => {
                let flags = *esds.get(pos + 2)?;
                pos += 3;
                if flags & 0x80 != 0 {
                    pos += 2;
                }
                if flags & 0x40 != 0 {
                    pos += 1 + usize::from(*esds.get(pos)?);
                }
                if flags & 0x20 != 0 {
                    pos += 2;
                }
            }
            // DecoderConfigDescriptor: object type and 12 more bytes.
            4 => {
                oti = *esds.get(pos)?;
                pos += 13;
            }
            5 => return Some((oti, esds.get(pos..pos + len)?)),
            _ => pos += len,
        }
    }
    None
}

fn mp4(file: &mut File, size: u64, path: &Path) -> Result<SourceInfo> {
    let moov = moov(file, size)?;
    let trak = boxes(&moov)
        .filter(|(k, ..)| k == b"trak")
        .map(|(_, s, e)| &moov[s..e])
        .find(|t| path_in(t, &[b"mdia", b"hdlr"]).and_then(|h| h.get(8..12)) == Some(b"soun"))
        .context("no audio track")?;
    let mdia = child(trak, b"mdia").context("no `mdia`")?;
    let mdhd = child(mdia, b"mdhd").context("no `mdhd`")?;
    let (timescale, duration) = match mdhd.first() {
        Some(1) => (
            be32(mdhd, 20),
            mdhd.get(24..32)
                .map(|d| u64::from_be_bytes(d.try_into().unwrap())),
        ),
        _ => (be32(mdhd, 12), be32(mdhd, 16).map(u64::from)),
    };
    let stbl = path_in(mdia, &[b"minf", b"stbl"]).context("no `stbl`")?;
    let stsz = child(stbl, b"stsz").context("no `stsz`")?;
    let bytes = match (be32(stsz, 4), be32(stsz, 8)) {
        (Some(0), Some(n)) => (0..n as usize)
            .map(|i| u64::from(be32(stsz, 12 + 4 * i).unwrap_or(0)))
            .sum(),
        (Some(each), Some(n)) => u64::from(each) * u64::from(n),
        _ => 0,
    };
    let bitrate_kbps = match (timescale, duration) {
        (Some(ts), Some(d)) if d > 0 => Some(kbps(bytes * 8 * u64::from(ts) / d)),
        _ => None,
    };
    // stsd: version and flags, entry count, then the first sample entry.
    let stsd = child(stbl, b"stsd").context("no `stsd`")?;
    let entry = stsd.get(8..).context("empty `stsd`")?;
    let fourcc: [u8; 4] = entry.get(4..8).context("short sample entry")?.try_into()?;
    let entry_channels = u32::from(be16(entry, 24).unwrap_or(0));
    let entry_rate = be32(entry, 32).unwrap_or(0) >> 16;
    // Children of an audio sample entry start after its 28 bytes (36 with
    // the box header), 16 or 36 more for QuickTime sound versions 1 and 2.
    let children = match be16(entry, 16) {
        Some(1) => entry.get(52..),
        Some(2) => entry.get(72..),
        _ => entry.get(36..),
    }
    .unwrap_or_default();
    let tag = String::from_utf8_lossy(&fourcc).into_owned();
    let mut info = SourceInfo {
        container: MP4.into(),
        codec: String::new(),
        codec_tag: tag,
        profile: None,
        sample_rate: entry_rate,
        bitrate_kbps,
        bit_depth: None,
        channels: entry_channels,
    };
    match &fourcc {
        b"mp4a" | b"drms" => {
            let (oti, config) = child(children, b"esds")
                .or_else(|| child(children, b"wave").and_then(|w| child(w, b"esds")))
                .and_then(esds_config)
                .context("no AAC decoder configuration")?;
            match oti {
                0x40 | 0x66..=0x68 => {
                    let a = asc(config).context("bad AudioSpecificConfig")?;
                    let implicit =
                        a.object_type == 2 && a.sbr.is_none() && &fourcc == b"mp4a" && he_aac(path);
                    let (rate, channels, profile) = aac_output(&a, implicit);
                    info.codec = "aac".into();
                    info.sample_rate = rate;
                    info.channels = if channels == 0 {
                        entry_channels
                    } else {
                        channels
                    };
                    info.profile = profile;
                }
                0x69 | 0x6B => info.codec = "mp3".into(),
                other => info.codec = format!("unknown (0x{other:02x})"),
            }
        }
        b"alac" => {
            // The `alac` box: version and flags, frame length, compatible
            // version, bit depth, three tuning bytes, channels, max run, max
            // frame bytes, average bitrate, sample rate.
            let cookie = child(children, b"alac").context("no ALAC configuration")?;
            info.codec = "alac".into();
            info.bit_depth = cookie.get(9).map(|&b| u32::from(b));
            info.channels = cookie.get(13).map_or(entry_channels, |&c| u32::from(c));
            info.sample_rate = be32(cookie, 24).unwrap_or(entry_rate);
        }
        b"fLaC" => {
            info.codec = "flac".into();
            if let Some(si) = child(children, b"dfLa")
                .and_then(|d| d.get(8..))
                .and_then(streaminfo)
            {
                (info.sample_rate, info.channels, info.bit_depth) = (si.0, si.1, Some(si.2));
            }
        }
        b"Opus" => info.codec = "opus".into(),
        b"ac-3" => info.codec = "ac3".into(),
        b"ec-3" => info.codec = "eac3".into(),
        b".mp3" => info.codec = "mp3".into(),
        _ => info.codec = format!("unknown ({})", info.codec_tag.trim_end()),
    }
    Ok(info)
}

// ------------------------------------------------------------------- Ogg ---

fn ogg(file: &mut File, size: u64) -> Result<SourceInfo> {
    let first = read_at(file, 0, 4096)?;
    let segments = usize::from(*first.get(26).context("short Ogg page")?);
    let packet = first.get(27 + segments..).context("short Ogg page")?;
    let last_granule = {
        let tail_at = size.saturating_sub(65536);
        let tail = read_at(file, tail_at, 65536)?;
        tail.windows(4)
            .rposition(|w| w == b"OggS")
            .and_then(|i| tail.get(i + 6..i + 14))
            .map(|g| u64::from_le_bytes(g.try_into().unwrap()))
    };
    let (codec, sample_rate, channels, bit_depth, samples) = if packet.starts_with(b"\x01vorbis") {
        let rate = le32(packet, 12).context("short Vorbis header")?;
        ("vorbis", rate, u32::from(packet[11]), None, last_granule)
    } else if packet.starts_with(b"OpusHead") {
        let pre_skip = u64::from(le16(packet, 10).unwrap_or(0));
        let samples = last_granule.map(|g| g.saturating_sub(pre_skip));
        (
            "opus",
            48000,
            u32::from(*packet.get(9).unwrap_or(&0)),
            None,
            samples,
        )
    } else if packet.starts_with(b"\x7fFLAC") {
        let (rate, channels, bits, _) = streaminfo(packet.get(17..).context("short FLAC header")?)
            .context("short STREAMINFO")?;
        ("flac", rate, channels, Some(bits), last_granule)
    } else {
        bail!("an Ogg stream baken does not recognise")
    };
    Ok(SourceInfo {
        container: "ogg".into(),
        codec: codec.into(),
        codec_tag: String::new(),
        profile: None,
        sample_rate,
        bitrate_kbps: samples.and_then(|s| average(size, s, sample_rate)),
        bit_depth,
        channels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mpeg_frame_headers() {
        // MPEG-1 Layer III, 320 kbps, 44.1 kHz, joint stereo.
        let f = frame(&[0xFF, 0xFB, 0xE0, 0x44]).unwrap();
        assert_eq!(
            (f.layer, f.kbps, f.rate, f.channels, f.len),
            (3, 320, 44100, 2, 1044)
        );
        // MPEG-1 Layer II, 384 kbps, 44.1 kHz.
        let f = frame(&[0xFF, 0xFD, 0xE0, 0x04]).unwrap();
        assert_eq!((f.layer, f.kbps, f.samples), (2, 384, 1152));
        // MPEG-2 Layer III, 64 kbps, 22.05 kHz, mono.
        let f = frame(&[0xFF, 0xF3, 0x80, 0xC4]).unwrap();
        assert_eq!(
            (f.mpeg1, f.kbps, f.rate, f.channels, f.samples),
            (false, 64, 22050, 1, 576)
        );
        assert_eq!(
            frame(&[0xFF, 0xF1, 0x50, 0x80]),
            None,
            "ADTS is not MPEG audio"
        );
    }

    #[test]
    fn audio_specific_configs() {
        // AAC LC, 44.1 kHz, stereo.
        let lc = asc(&[0x12, 0x10]).unwrap();
        assert_eq!(aac_output(&lc, false), (44100, 2, Some("LC".into())));
        assert_eq!(aac_output(&lc, true).2.as_deref(), Some("HE-AAC"));
        // Explicit HE-AAC: object type 5, core 22.05 kHz, SBR to 44.1 kHz,
        // then the core object type (LC).
        let he = asc(&[0x2B, 0x92, 0x08, 0x00]).unwrap();
        assert_eq!(aac_output(&he, false), (44100, 2, Some("HE-AAC".into())));
        // HE-AAC v2: object type 29, mono core with parametric stereo.
        let v2 = asc(&[0xEB, 0x8A, 0x08, 0x00]).unwrap();
        assert_eq!(aac_output(&v2, false), (44100, 2, Some("HE-AACv2".into())));
        // Backward-compatible signalling: LC 22.05 kHz, then 0x2B7, SBR 44.1 kHz.
        let compat = asc(&[0x13, 0x90, 0x56, 0xE5, 0xA0]).unwrap();
        assert_eq!(
            aac_output(&compat, false),
            (44100, 2, Some("HE-AAC".into()))
        );
    }

    #[test]
    fn aiff_sample_rates() {
        assert_eq!(
            extended(&[0x40, 0x0E, 0xAC, 0x44, 0, 0, 0, 0, 0, 0]),
            Some(44100.0)
        );
        assert_eq!(
            extended(&[0x40, 0x0F, 0xBB, 0x80, 0, 0, 0, 0, 0, 0]),
            Some(96000.0)
        );
    }
}
