//! What [`super::probe`] does not say about a file, read from its first bytes: the WAV
//! format tag (`probe` gives the subformat of `WAVE_FORMAT_EXTENSIBLE`), the
//! AIFF-C compression type, and whether an MP3 is VBR without a Xing or VBRI
//! header.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// `wFormatTag` of `WAVE_FORMAT_EXTENSIBLE`.
pub const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// Enough for the WAV/AIFF chunk headers and a few hundred MP3 frames.
const HEAD: u64 = 512 * 1024;

/// `HEAD` bytes of the file from `offset`.
fn window(path: &Path, offset: u64) -> Option<Vec<u8>> {
    let mut file = File::open(path).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = Vec::new();
    file.take(HEAD).read_to_end(&mut buf).ok()?;
    Some(buf)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Header {
    /// `wFormatTag` of the `fmt ` chunk: 1 PCM, 3 IEEE float, 0xFFFE extensible.
    pub wav_format_tag: Option<u16>,
    /// Compression type of an AIFF-C file (`NONE`, `sowt`, `fl32`…); `None`
    /// for plain AIFF and everything else.
    pub aifc_compression: Option<String>,
    /// The bitrate changes between frames and the first frame carries no
    /// Xing or VBRI header, so a player cannot tell the length or seek.
    pub vbr_without_header: bool,
}

/// `is_mp3` from [`super::probe`], so PCM that happens to look like frame syncs is
/// never walked as MP3.
pub fn read(path: &Path, is_mp3: bool) -> Header {
    let Some(buf) = window(path, 0) else {
        return Header::default();
    };
    // An ID3v2 tag with a cover in it is easily larger than the window, so
    // the frames are read from where the tag ends (issue #331).
    let vbr_without_header = is_mp3
        && match id3v2_len(&buf) {
            0 => mp3_vbr_without_header(&buf),
            tag => window(path, tag as u64).is_some_and(|audio| mp3_vbr_without_header(&audio)),
        };
    Header {
        wav_format_tag: wav_format_tag(&buf),
        aifc_compression: aifc_compression(&buf),
        vbr_without_header,
    }
}

fn chunk<'a>(buf: &'a [u8], id: &[u8; 4], big_endian: bool) -> Option<&'a [u8]> {
    let mut off = 12;
    while off + 8 <= buf.len() {
        let size: [u8; 4] = buf[off + 4..off + 8].try_into().ok()?;
        let len = if big_endian {
            u32::from_be_bytes(size)
        } else {
            u32::from_le_bytes(size)
        } as usize;
        if &buf[off..off + 4] == id {
            return buf.get(off + 8..off + 8 + len);
        }
        off += 8 + len + (len & 1);
    }
    None
}

fn wav_format_tag(buf: &[u8]) -> Option<u16> {
    if !(buf.starts_with(b"RIFF") && buf.get(8..12) == Some(b"WAVE")) {
        return None;
    }
    let fmt = chunk(buf, b"fmt ", false)?;
    Some(u16::from_le_bytes(fmt.get(..2)?.try_into().ok()?))
}

fn aifc_compression(buf: &[u8]) -> Option<String> {
    if !(buf.starts_with(b"FORM") && buf.get(8..12) == Some(b"AIFC")) {
        return None;
    }
    // COMM: channels u16, frames u32, bits u16, rate 80-bit float, then the type.
    let comm = chunk(buf, b"COMM", true)?;
    Some(String::from_utf8_lossy(comm.get(18..22)?).into_owned())
}

/// Bitrate in kbps, length in bytes and side-information size of the MPEG
/// Layer III frame at `b`.
fn frame(b: &[u8]) -> Option<(u32, usize, usize)> {
    if b.len() < 4 || b[0] != 0xFF || b[1] & 0xE0 != 0xE0 {
        return None;
    }
    let version = (b[1] >> 3) & 3; // 3 = MPEG-1, 2 = MPEG-2, 0 = MPEG-2.5
    let layer = (b[1] >> 1) & 3; // 1 = Layer III
    let br_index = (b[2] >> 4) as usize;
    let sr_index = ((b[2] >> 2) & 3) as usize;
    if version == 1 || layer != 1 || br_index == 0 || br_index == 15 || sr_index == 3 {
        return None;
    }
    const V1: [u32; 15] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ];
    const V2: [u32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    let (bitrate, rates, samples) = match version {
        3 => (V1[br_index], [44100, 48000, 32000], 144),
        2 => (V2[br_index], [22050, 24000, 16000], 72),
        _ => (V2[br_index], [11025, 12000, 8000], 72),
    };
    let padding = ((b[2] >> 1) & 1) as usize;
    let len = samples * bitrate as usize * 1000 / rates[sr_index] + padding;
    let mono = b[3] >> 6 == 3;
    let side_info = match (version == 3, mono) {
        (true, false) => 32,
        (true, true) | (false, false) => 17,
        (false, true) => 9,
    };
    Some((bitrate, len, side_info))
}

/// Length of the ID3v2 tag `buf` starts with, header and footer included; 0
/// without one.
fn id3v2_len(buf: &[u8]) -> usize {
    if !buf.starts_with(b"ID3") || buf.len() < 10 {
        return 0;
    }
    let size = buf[6..10]
        .iter()
        .fold(0usize, |acc, &b| (acc << 7) | (b & 0x7F) as usize);
    10 + size + if buf[5] & 0x10 != 0 { 10 } else { 0 }
}

/// Where the MPEG stream in `buf` starts: the first frame that is followed by
/// another one, so a stray sync pattern in padding is not taken for it.
fn first_frame(buf: &[u8]) -> Option<usize> {
    (0..buf.len().saturating_sub(4)).find(|&i| {
        frame(&buf[i..])
            .is_some_and(|(_, len, _)| len > 0 && buf.get(i + len..).and_then(frame).is_some())
    })
}

/// What rekordbox makes of an MP3 whose first frame is a `Xing` or `Info`
/// header. Two rules, measured with single-bit variants of one file analysed
/// by rekordbox 7.2.20 and on a library of 521 MP3s (issue #400); neither
/// depends on the tag name, the encoder string, or a table of contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderFrame {
    /// Samples in the frame: 1152 for MPEG-1, 576 for MPEG-2 and 2.5.
    pub samples: u32,
    /// The tag is `Xing`, not `Info`.
    pub xing: bool,
    /// rekordbox decodes the frame as a frame of silence, so waveforms, beat
    /// grids, and cues are timed with it in front: its channel mode is the
    /// next frame's.
    pub played: bool,
    /// rekordbox counts the frame in `PVBR`: byte 3 of its header (channel
    /// mode, copyright, original, emphasis) is the next frame's, the mode
    /// extension aside. ffmpeg up to 9.0 writes that byte as `00` over
    /// libmp3lame's frames, which rekordbox neither counts nor plays when
    /// they are joint stereo.
    pub counted: bool,
}

/// The header frame `first` starts with, `next` being the frame after it.
pub fn header_frame(first: &[u8], next: &[u8]) -> Option<HeaderFrame> {
    let (_, _, side_info) = frame(first)?;
    frame(next)?;
    let xing = match first.get(4 + side_info..8 + side_info)? {
        b"Xing" => true,
        b"Info" => false,
        _ => return None,
    };
    Some(HeaderFrame {
        samples: if (first[1] >> 3) & 3 == 3 { 1152 } else { 576 },
        xing,
        played: first[3] >> 6 == next[3] >> 6,
        counted: first[3] & !0x30 == next[3] & !0x30,
    })
}

/// The start of an MP3 after its ID3v2 tag, and where its first frame is in
/// that window.
fn stream_head<R: Read + Seek>(file: &mut R) -> Option<(u64, Vec<u8>, usize)> {
    let mut head = |offset: u64| -> Option<Vec<u8>> {
        file.seek(SeekFrom::Start(offset)).ok()?;
        let mut buf = Vec::new();
        file.by_ref().take(HEAD).read_to_end(&mut buf).ok()?;
        Some(buf)
    };
    let mut buf = head(0)?;
    let tag = id3v2_len(&buf) as u64;
    if tag > 0 {
        buf = head(tag)?;
    }
    let start = first_frame(&buf)?;
    Some((tag, buf, start))
}

/// The header frame an MP3 starts with; `None` without one and for other
/// formats.
pub(crate) fn header_frame_of<R: Read + Seek>(file: &mut R) -> Option<HeaderFrame> {
    let (_, buf, start) = stream_head(file)?;
    let (_, len, _) = frame(&buf[start..])?;
    header_frame(&buf[start..], buf.get(start + len..)?)
}

/// Samples of silence rekordbox decodes in front of an MP3's audio: its
/// header frame when rekordbox plays it, else 0.
pub fn lead_samples<R: Read + Seek>(file: &mut R) -> Option<u32> {
    header_frame_of(file)
        .filter(|h| h.played)
        .map(|h| h.samples)
}

/// CRC-16 (ARC) as LAME uses it for its tag.
fn crc16(data: &[u8]) -> u16 {
    data.iter().fold(0u16, |crc, &b| {
        (0..8).fold(crc ^ u16::from(b), |c, _| match c & 1 {
            1 => (c >> 1) ^ 0xA001,
            _ => c >> 1,
        })
    })
}

/// Give the header frame of the MP3 at `path` byte 3 of the frame after it,
/// so that rekordbox both plays and counts it whichever ffmpeg wrote the file
/// (ffmpeg 9.1 does the same itself), and fix the LAME tag's CRC, which
/// covers that byte. Nothing changes when the frame already matches or there
/// is none. Returns whether rekordbox plays the header frame now.
pub(crate) fn match_header_frame(path: &Path) -> std::io::Result<bool> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    let Some((tag, buf, start)) = stream_head(&mut file) else {
        return Ok(false);
    };
    let Some((_, len, side_info)) = frame(&buf[start..]) else {
        return Ok(false);
    };
    let Some(header) = buf
        .get(start + len..)
        .and_then(|next| header_frame(&buf[start..], next))
    else {
        return Ok(false);
    };
    if header.counted {
        return Ok(true);
    }
    let (Some(first), Some(&byte)) = (buf.get(start..start + len), buf.get(start + len + 3)) else {
        return Ok(false);
    };
    let mut first = first.to_vec();
    first[3] = byte;
    // The LAME tag follows the 116 bytes of `Xing` data; its CRC covers the
    // frame up to itself and is fixed only when it held before.
    let crc_at = 4 + side_info + 154;
    if first.len() >= crc_at + 2
        && first[crc_at..crc_at + 2] == crc16(&buf[start..start + crc_at]).to_be_bytes()
    {
        let crc = crc16(&first[..crc_at]).to_be_bytes();
        first[crc_at..crc_at + 2].copy_from_slice(&crc);
    }
    let at = tag + start as u64;
    file.seek(SeekFrom::Start(at))?;
    std::io::Write::write_all(&mut file, &first[..(crc_at + 2).min(first.len())])?;
    Ok(true)
}

/// `buf` is the start of the MPEG stream, after any ID3v2 tag.
fn mp3_vbr_without_header(buf: &[u8]) -> bool {
    let Some(start) = first_frame(buf) else {
        return false;
    };
    let (_, _, side_info) = frame(&buf[start..]).unwrap();
    let tag_at = |at: usize| buf.get(start + at..start + at + 4);
    if matches!(tag_at(4 + side_info), Some(b"Xing") | Some(b"Info")) || tag_at(36) == Some(b"VBRI")
    {
        return false;
    }
    let mut rates = Vec::new();
    let mut i = start;
    while let Some((bitrate, len, _)) = buf.get(i..).and_then(frame) {
        rates.push(bitrate);
        i += len;
    }
    rates.iter().any(|&r| r != rates[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn riff_wav(tag: u16) -> Vec<u8> {
        let mut b = b"RIFF\0\0\0\0WAVE".to_vec();
        b.extend_from_slice(b"LIST\x04\0\0\0INFO");
        b.extend_from_slice(b"fmt \x10\0\0\0");
        b.extend_from_slice(&tag.to_le_bytes());
        b.extend_from_slice(&[0; 14]);
        b
    }

    #[test]
    fn wav_format_tag_is_read_past_other_chunks() {
        assert_eq!(wav_format_tag(&riff_wav(1)), Some(1));
        assert_eq!(
            wav_format_tag(&riff_wav(WAVE_FORMAT_EXTENSIBLE)),
            Some(0xFFFE)
        );
        assert_eq!(wav_format_tag(b"FORM\0\0\0\0AIFF"), None);
    }

    #[test]
    fn aifc_compression_type() {
        let mut b = b"FORM\0\0\0\0AIFC".to_vec();
        b.extend_from_slice(b"FVER\0\0\0\x04\xA2\x80\x51\x40");
        b.extend_from_slice(b"COMM\0\0\0\x18");
        b.extend_from_slice(&[0, 2, 0, 0, 0, 0, 0, 16]);
        b.extend_from_slice(&[0x40, 0x0E, 0xAC, 0x44, 0, 0, 0, 0, 0, 0]);
        b.extend_from_slice(b"sowt\0\0");
        assert_eq!(aifc_compression(&b).as_deref(), Some("sowt"));
        let mut aiff = b.clone();
        aiff[8..12].copy_from_slice(b"AIFF");
        assert_eq!(aifc_compression(&aiff), None);
    }

    /// An MPEG-1 Layer III stereo frame at 44.1 kHz, zero-filled.
    fn mp3_frame(br_index: u8, body: &[u8]) -> Vec<u8> {
        let h = [0xFF, 0xFB, br_index << 4, 0x00];
        let (bitrate, len, _) = frame(&h).unwrap();
        assert!(bitrate > 0);
        let mut f = h.to_vec();
        f.extend_from_slice(body);
        f.resize(len, 0);
        f
    }

    #[test]
    fn vbr_needs_changing_bitrates_and_no_header() {
        let cbr: Vec<u8> = (0..20).flat_map(|_| mp3_frame(9, &[])).collect();
        assert!(!mp3_vbr_without_header(&cbr));

        let vbr: Vec<u8> = (0..20)
            .flat_map(|i| mp3_frame(if i % 2 == 0 { 9 } else { 14 }, &[]))
            .collect();
        assert!(mp3_vbr_without_header(&vbr));

        let mut xing = [0u8; 36];
        xing[32..].copy_from_slice(b"Xing");
        let mut with_header = mp3_frame(9, &xing);
        with_header.extend_from_slice(&vbr);
        assert!(!mp3_vbr_without_header(&with_header));
    }

    /// An ID3 tag, a header frame with `tag` and byte 3 `first`, then ten
    /// frames with byte 3 `next`.
    fn with_header(tag: &[u8; 4], first: u8, next: u8) -> Vec<u8> {
        let mut body = [0u8; 40];
        body[32..36].copy_from_slice(tag);
        body[39] = 0x0f;
        let mut file = b"ID3\x03\0\0\0\0\0\x0a".to_vec();
        file.resize(20, 0);
        let mut header = mp3_frame(14, &body);
        header[3] = first;
        file.extend(header);
        for _ in 0..10 {
            let mut f = mp3_frame(14, &[]);
            f[3] = next;
            file.extend(f);
        }
        file
    }

    /// Issue #400: rekordbox counts the header frame when byte 3 matches the
    /// next frame's (mode extension aside) and plays it when the channel
    /// mode does, whatever the tag.
    #[test]
    fn rekordbox_plays_and_counts_a_header_frame_by_its_header_byte() {
        let of = |file: Vec<u8>| header_frame_of(&mut std::io::Cursor::new(file));
        let h = |tag, first, next| of(with_header(tag, first, next)).unwrap();
        for tag in [b"Info", b"Xing"] {
            // LAME: same byte, or only the mode extension differs
            for (first, next) in [(0x44, 0x44), (0x64, 0x44), (0x04, 0x04)] {
                let x = h(tag, first, next);
                assert!(x.played && x.counted, "{first:02x} {next:02x}");
                assert_eq!((x.samples, x.xing), (1152, tag == b"Xing"));
            }
            // original, copyright, or emphasis differ: played, not counted
            for first in [0x40, 0x4c, 0x45] {
                let x = h(tag, first, 0x44);
                assert!(x.played && !x.counted, "{first:02x}");
            }
            // channel mode differs (ffmpeg 9.0 over joint stereo): neither
            let x = h(tag, 0x00, 0x44);
            assert!(!x.played && !x.counted);
        }
        let mut lead = std::io::Cursor::new(with_header(b"Info", 0x00, 0x44));
        assert_eq!(lead_samples(&mut lead), None);
        let mut lead = std::io::Cursor::new(with_header(b"Xing", 0x40, 0x44));
        assert_eq!(lead_samples(&mut lead), Some(1152));
        assert_eq!(of(with_header(b"VBRI", 0x44, 0x44)), None);
        let cbr: Vec<u8> = (0..10).flat_map(|_| mp3_frame(14, &[])).collect();
        assert_eq!(of(cbr), None);
        assert_eq!(of(b"fLaC".to_vec()), None);
    }

    #[test]
    fn a_header_frame_is_given_the_next_frames_byte_and_a_valid_tag_crc() {
        let mut file = with_header(b"Info", 0x00, 0x44);
        let frame_at = 20;
        file[frame_at + 156..frame_at + 160].copy_from_slice(b"Lavc");
        let crc = crc16(&file[frame_at..frame_at + 190]).to_be_bytes();
        file[frame_at + 190..frame_at + 192].copy_from_slice(&crc);
        let path = std::env::temp_dir().join(format!("baken-header-{}.mp3", std::process::id()));
        std::fs::write(&path, &file).unwrap();
        assert!(match_header_frame(&path).unwrap());
        let patched = std::fs::read(&path).unwrap();
        assert_eq!(patched[frame_at + 3], 0x44);
        assert_eq!(
            patched[frame_at + 190..frame_at + 192],
            crc16(&patched[frame_at..frame_at + 190]).to_be_bytes()
        );
        let changed = (0..file.len()).filter(|&i| file[i] != patched[i]).count();
        assert!(changed <= 3, "{changed} bytes changed");
        let h = header_frame_of(&mut std::fs::File::open(&path).unwrap()).unwrap();
        assert!(h.played && h.counted);
        // a second run, and a file without a header frame, change nothing
        assert!(match_header_frame(&path).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), patched);
        let cbr: Vec<u8> = (0..10).flat_map(|_| mp3_frame(14, &[])).collect();
        std::fs::write(&path, &cbr).unwrap();
        assert!(!match_header_frame(&path).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), cbr);
        std::fs::remove_file(&path).unwrap();
    }

    /// Issue #331: a tag larger than the window hid the frames behind it.
    #[test]
    fn vbr_is_found_behind_an_id3_tag_of_any_size() {
        let vbr: Vec<u8> = (0..20)
            .flat_map(|i| mp3_frame(if i % 2 == 0 { 9 } else { 14 }, &[]))
            .collect();
        let dir = std::env::temp_dir();
        for tag_len in [0usize, 300, HEAD as usize + 4096] {
            let mut file = Vec::new();
            if tag_len > 0 {
                file.extend_from_slice(b"ID3\x03\0\0");
                file.extend((0..4).rev().map(|i| (tag_len >> (7 * i) & 0x7f) as u8));
                file.resize(10 + tag_len, 0);
            }
            file.extend_from_slice(&vbr);
            let path = dir.join(format!("baken-id3-{tag_len}-{}.mp3", std::process::id()));
            std::fs::write(&path, &file).unwrap();
            let header = read(&path, true);
            let _ = std::fs::remove_file(&path);
            assert!(header.vbr_without_header, "tag of {tag_len} bytes");
        }
    }
}
