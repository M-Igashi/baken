//! FLAC gain without ffmpeg (issue #412): symphonia decodes the frames to
//! the stream's own integers, each sample is scaled the way `pcm` scales
//! WAV and AIFF, and [`encoder`] writes new frames. The metadata blocks go
//! back as they were, except for three: STREAMINFO is written for the new
//! audio (sample count and MD5 included, which rekordbox's `PVB2` and
//! expressport's seek table rebuild rely on, #375 and #219), the ReplayGain
//! comments go (#327), and the seek table is dropped because its byte
//! offsets no longer hold (ffmpeg wrote none either).

mod encoder;
mod md5;

use super::replaygain;
use anyhow::{bail, Context, Result};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

const STREAMINFO: u8 = 0;
const SEEKTABLE: u8 = 3;
const VORBIS_COMMENT: u8 = 4;
const LAST: u8 = 0x80;

struct Stream {
    rate: u32,
    channels: usize,
    bits: u32,
    total: u64,
}

/// What comes before the audio: an ID3v2 tag some taggers put in front of
/// `fLaC`, the stream parameters, and the blocks that go back out.
struct Head {
    prefix: Vec<u8>,
    stream: Stream,
    blocks: Vec<(u8, Vec<u8>)>,
}

fn read_head(file: &mut impl Read) -> io::Result<Option<Head>> {
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)?;
    let mut prefix = Vec::new();
    if &magic[..3] == b"ID3" {
        let mut head = [0u8; 10];
        head[..4].copy_from_slice(&magic);
        file.read_exact(&mut head[4..])?;
        let Some(len) = replaygain::id3v2_len(&head) else {
            return Ok(None);
        };
        let footer = if head[5] & 0x10 != 0 { 10 } else { 0 };
        prefix = head.to_vec();
        prefix.resize(len + footer, 0);
        file.read_exact(&mut prefix[10..])?;
        file.read_exact(&mut magic)?;
    }
    if &magic != b"fLaC" {
        return Ok(None);
    }
    let mut stream = None;
    let mut blocks = Vec::new();
    loop {
        let mut header = [0u8; 4];
        file.read_exact(&mut header)?;
        let kind = header[0] & !LAST;
        let len = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
        let mut payload = vec![0u8; len];
        file.read_exact(&mut payload)?;
        match (kind, &stream) {
            (STREAMINFO, None) if len == 34 => stream = Some(parse_streaminfo(&payload)),
            (_, None) | (STREAMINFO, _) | (127, _) => return Ok(None),
            (SEEKTABLE, _) => {}
            (VORBIS_COMMENT, _) => blocks.push((kind, without_gain(payload))),
            _ => blocks.push((kind, payload)),
        }
        if header[0] & LAST != 0 {
            break;
        }
    }
    let stream = stream.expect("the first block was STREAMINFO");
    let supported = (4..=32).contains(&stream.bits) && (1..=8).contains(&stream.channels);
    Ok(supported.then_some(Head {
        prefix,
        stream,
        blocks,
    }))
}

fn parse_streaminfo(b: &[u8]) -> Stream {
    let packed = u64::from_be_bytes(b[10..18].try_into().expect("8 bytes"));
    Stream {
        rate: (packed >> 44) as u32,
        channels: ((packed >> 41) & 0x7) as usize + 1,
        bits: ((packed >> 36) & 0x1F) as u32 + 1,
        total: packed & 0xF_FFFF_FFFF,
    }
}

/// A Vorbis comment block without its ReplayGain comments; as it was when it
/// cannot be read with certainty.
fn without_gain(block: Vec<u8>) -> Vec<u8> {
    let u32_at = |at: usize| -> Option<usize> {
        Some(u32::from_le_bytes(block.get(at..at + 4)?.try_into().ok()?) as usize)
    };
    let parse = || -> Option<Vec<u8>> {
        let vendor = u32_at(0)?;
        let count_at = 4usize.checked_add(vendor)?;
        let count = u32_at(count_at)?;
        let mut kept = Vec::new();
        let mut pos = count_at + 4;
        for _ in 0..count {
            let len = u32_at(pos)?;
            let comment = block.get(pos + 4..pos.checked_add(4 + len)?)?;
            let name = comment.split(|&b| b == b'=').next().unwrap_or_default();
            if !replaygain::is_gain_name(&String::from_utf8_lossy(name)) {
                kept.push(&block[pos..pos + 4 + len]);
            }
            pos += 4 + len;
        }
        let mut out = block[..count_at].to_vec();
        out.extend_from_slice(&(kept.len() as u32).to_le_bytes());
        kept.iter().for_each(|c| out.extend_from_slice(c));
        out.extend_from_slice(&block[pos..]);
        Some(out)
    };
    parse().unwrap_or(block)
}

/// Whether [`apply_gain`] takes this file: a `.flac` whose stream header it
/// reads, up to eight channels of 4 to 32 bits.
pub(super) fn handles(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("flac"))
        && File::open(path)
            .and_then(|mut f| read_head(&mut io::BufReader::new(&mut f)))
            .is_ok_and(|head| head.is_some())
}

/// Decode `path` and feed every sample, scaled by `gain_db`, to `encoder`.
fn encode_scaled<W: Write>(
    path: &Path,
    stream: &Stream,
    gain_db: f64,
    encoder: &mut encoder::Encoder<W>,
) -> Result<u64> {
    let source = MediaSourceStream::new(Box::new(File::open(path)?), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("flac");
    let mut format = symphonia::default::get_probe().probe(
        &hint,
        source,
        FormatOptions::default(),
        MetadataOptions::default(),
    )?;
    let track = format
        .default_track(TrackType::Audio)
        .context("no audio track")?;
    let track_id = track.id;
    let params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .context("no audio codec parameters")?
        .clone();
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())?;

    let gain = 10f64.powf(gain_db / 20.0);
    let max = (1i64 << (stream.bits - 1)) - 1;
    let shift = 32 - stream.bits;
    let mut decoded: Vec<i32> = Vec::new();
    let mut scaled: Vec<i64> = Vec::new();
    let mut frames = 0u64;
    while let Some(packet) = format.next_packet()? {
        if packet.track_id != track_id {
            continue;
        }
        // A frame that does not decode would leave a hole in the new file.
        let buf = decoder
            .decode(&packet)
            .with_context(|| format!("FLAC frame at sample {frames} does not decode"))?;
        let spec = buf.spec();
        if spec.channels().count() != stream.channels || spec.rate() != stream.rate {
            bail!("the stream's parameters change mid-file");
        }
        buf.copy_to_vec_interleaved(&mut decoded);
        // symphonia left-justifies every depth in 32 bits.
        scaled.clear();
        scaled.extend(decoded.iter().map(|&s| {
            let v = i64::from(s >> shift);
            ((v as f64 * gain).round_ties_even() as i64).clamp(-max - 1, max)
        }));
        encoder.push(&scaled)?;
        frames += (decoded.len() / stream.channels) as u64;
    }
    Ok(frames)
}

/// Apply `gain_db` to the FLAC at `path`, which [`handles`] accepted,
/// through a sibling temp file that then takes its place and its
/// permissions (issue #328).
pub(super) fn apply_gain(path: &Path, gain_db: f64) -> Result<()> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("flac");
    let temp = crate::fsname::native(&path.with_extension(format!("tmp.{ext}")));
    let write = || -> Result<()> {
        let head =
            read_head(&mut io::BufReader::new(File::open(path)?))?.context("not a FLAC stream")?;
        let mut out = BufWriter::with_capacity(1 << 20, File::create(&temp)?);
        out.write_all(&head.prefix)?;
        out.write_all(b"fLaC")?;
        let info_at = head.prefix.len() as u64 + 8;
        let last = |i: usize| if i + 1 == head.blocks.len() { LAST } else { 0 };
        out.write_all(&[if head.blocks.is_empty() { LAST } else { 0 }, 0, 0, 34])?;
        out.write_all(&[0; 34])?;
        for (i, (kind, payload)) in head.blocks.iter().enumerate() {
            let len = (payload.len() as u32).to_be_bytes();
            out.write_all(&[kind | last(i), len[1], len[2], len[3]])?;
            out.write_all(payload)?;
        }

        let s = &head.stream;
        let mut encoder = encoder::Encoder::new(out, s.rate, s.channels, s.bits);
        let frames = encode_scaled(path, s, gain_db, &mut encoder)?;
        // A count of 0 means the encoder that wrote it did not know (a piped
        // encode); otherwise every sample must have come through.
        if s.total != 0 && frames != s.total {
            bail!("decoded {frames} samples where STREAMINFO says {}", s.total);
        }
        let (out, streaminfo) = encoder.finish()?;
        let mut file = out.into_inner().map_err(io::IntoInnerError::into_error)?;
        file.seek(SeekFrom::Start(info_at))?;
        file.write_all(&streaminfo)?;
        drop(file);
        if !head.prefix.is_empty() {
            replaygain::strip_leading_id3v2(&temp)?;
        }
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
    use std::io::Cursor;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("baken-flac-{name}-{}", std::process::id()));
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
    fn music(frames: usize, channels: usize, bits: u32, rate: u32) -> Vec<i64> {
        let full = (1i64 << (bits - 1)) - 1;
        let mut noise = Noise(u64::from(bits) * 31 + channels as u64);
        (0..frames * channels)
            .map(|i| {
                let (t, c) = ((i / channels) as f64, (i % channels) as f64);
                let v = 0.6 * (2.0 * std::f64::consts::PI * 440.0 * t / f64::from(rate) + c).sin();
                ((v * full as f64) as i64 + noise.next((full / 50).max(1))).clamp(-full - 1, full)
            })
            .collect()
    }

    fn flac_bytes(samples: &[i64], rate: u32, channels: usize, bits: u32) -> Vec<u8> {
        let mut encoder = encoder::Encoder::new(Vec::new(), rate, channels, bits);
        // Uneven pushes, as packets of another encoder arrive.
        for piece in samples.chunks(channels * 1153) {
            encoder.push(piece).unwrap();
        }
        let (frames, info) = encoder.finish().unwrap();
        [&b"fLaC"[..], &[LAST, 0, 0, 34], &info, &frames].concat()
    }

    /// The samples symphonia decodes, right-justified, and whether the MD5
    /// in STREAMINFO matched them.
    fn decode(bytes: Vec<u8>, bits: u32) -> (Vec<i64>, Option<bool>) {
        let source = MediaSourceStream::new(Box::new(Cursor::new(bytes)), Default::default());
        let mut hint = Hint::new();
        hint.with_extension("flac");
        let mut format = symphonia::default::get_probe()
            .probe(
                &hint,
                source,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .unwrap();
        let params = format
            .default_track(TrackType::Audio)
            .unwrap()
            .codec_params
            .clone();
        let options = AudioDecoderOptions::default().verify(true);
        let mut decoder = symphonia::default::get_codecs()
            .make_audio_decoder(params.as_ref().unwrap().audio().unwrap(), &options)
            .unwrap();
        let mut out = Vec::new();
        let mut buf: Vec<i32> = Vec::new();
        while let Ok(Some(packet)) = format.next_packet() {
            decoder
                .decode(&packet)
                .unwrap()
                .copy_to_vec_interleaved(&mut buf);
            out.extend(buf.iter().map(|&s| i64::from(s >> (32 - bits))));
        }
        (out, decoder.finalize().verify_ok)
    }

    fn round_trip(samples: &[i64], rate: u32, channels: usize, bits: u32) {
        let bytes = flac_bytes(samples, rate, channels, bits);
        let what = format!(
            "{rate} Hz, {channels} ch, {bits} bit, {} samples",
            samples.len()
        );
        let (decoded, verified) = decode(bytes, bits);
        assert_eq!(decoded.len(), samples.len(), "{what}");
        assert!(decoded == samples, "{what}: samples differ");
        assert_eq!(verified, Some(true), "{what}: MD5");
    }

    #[test]
    fn every_depth_and_layout_comes_back_exactly() {
        for (rate, channels, bits) in [
            (44100, 2, 16),
            (48000, 2, 24),
            (96000, 1, 24),
            (44100, 1, 16),
            (22050, 2, 8),
            (32000, 2, 12),
            (88200, 2, 20),
            (44100, 2, 18),
            (192000, 2, 32),
            (11025, 3, 16),
            (7350, 6, 24),
            (384000, 2, 24),
            (50000, 1, 16),
        ] {
            for frames in [1, 3, 4095, 4096, 4097, 3 * 4096 + 17] {
                round_trip(&music(frames, channels, bits, rate), rate, channels, bits);
            }
        }
    }

    #[test]
    fn silence_noise_and_full_scale_come_back_exactly() {
        let mut noise = Noise(7);
        for bits in [16, 24, 32] {
            let full = (1i64 << (bits - 1)) - 1;
            let frames = 2 * 4096 + 100;
            let silence = vec![0i64; frames * 2];
            let white: Vec<i64> = (0..frames * 2).map(|_| noise.next(full)).collect();
            let square: Vec<i64> = (0..frames * 2)
                .map(|i| {
                    if (i / 2 / 37) % 2 == 0 {
                        full
                    } else {
                        -full - 1
                    }
                })
                .collect();
            let same: Vec<i64> = music(frames, 1, bits, 44100)
                .into_iter()
                .flat_map(|s| [s, s])
                .collect();
            let opposite: Vec<i64> = music(frames, 1, bits, 44100)
                .into_iter()
                .flat_map(|s| [s, -s - 1])
                .collect();
            for samples in [silence, white, square, same, opposite] {
                round_trip(&samples, 44100, 2, bits);
            }
        }
    }

    #[test]
    fn music_compresses() {
        let samples = music(10 * 4096, 2, 16, 44100);
        let bytes = flac_bytes(&samples, 44100, 2, 16);
        // A sine with noise 34 dB down: the noise alone takes about 11 bits.
        assert!(
            bytes.len() < samples.len() * 2 * 3 / 4,
            "{} bytes",
            bytes.len()
        );
    }

    fn block(kind: u8, payload: &[u8]) -> (u8, Vec<u8>) {
        (kind, payload.to_vec())
    }

    fn picture(kind: u32, data: &[u8]) -> Vec<u8> {
        let mut p = kind.to_be_bytes().to_vec();
        for field in [&b"image/jpeg"[..], b""] {
            p.extend_from_slice(&(field.len() as u32).to_be_bytes());
            p.extend_from_slice(field);
        }
        [1u32, 1, 24, 0, data.len() as u32]
            .iter()
            .for_each(|v| p.extend_from_slice(&v.to_be_bytes()));
        p.extend_from_slice(data);
        p
    }

    /// A non-CD cue sheet with one track at sample 0 and the lead-out.
    fn cuesheet(lead_out: u64) -> Vec<u8> {
        let mut c = vec![0u8; 128 + 8 + 259];
        c.push(2);
        for (offset, number, indexes) in [(0u64, 1u8, 1u8), (lead_out, 255, 0)] {
            c.extend_from_slice(&offset.to_be_bytes());
            c.push(number);
            c.extend_from_slice(&[0; 12 + 14]);
            c.push(indexes);
            if indexes == 1 {
                c.extend_from_slice(&[0; 8]);
                c.extend_from_slice(&[1, 0, 0, 0]);
            }
        }
        c
    }

    fn vorbis(comments: &[&str]) -> Vec<u8> {
        let mut v = 6u32.to_le_bytes().to_vec();
        v.extend_from_slice(b"vendor");
        v.extend_from_slice(&(comments.len() as u32).to_le_bytes());
        for c in comments {
            v.extend_from_slice(&(c.len() as u32).to_le_bytes());
            v.extend_from_slice(c.as_bytes());
        }
        v
    }

    fn blocks_of(file: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut pos = file.windows(4).position(|w| w == b"fLaC").unwrap() + 4;
        let mut out = Vec::new();
        loop {
            let len = u32::from_be_bytes([0, file[pos + 1], file[pos + 2], file[pos + 3]]) as usize;
            out.push((file[pos], file[pos + 4..pos + 4 + len].to_vec()));
            if file[pos] & LAST != 0 {
                return out;
            }
            pos += 4 + len;
        }
    }

    #[test]
    fn gain_keeps_every_block_but_the_seek_table_and_replaygain() {
        let dir = scratch("blocks");
        let path = dir.join("tagged.flac");
        let samples = music(3 * 4096 + 5, 2, 16, 44100);
        let plain = flac_bytes(&samples, 44100, 2, 16);
        let frames = &plain[8 + 34..];
        let info = plain[8..8 + 34].to_vec();
        let comments = vorbis(&[
            "TITLE=Bake'n Deck",
            "REPLAYGAIN_TRACK_GAIN=-3.2 dB",
            "replaygain_album_peak=0.9",
            "R128_TRACK_GAIN=12",
            "ARTIST=A=B",
        ]);
        let blocks = [
            block(STREAMINFO, &info),
            block(VORBIS_COMMENT, &comments),
            block(6, &picture(3, b"front cover")),
            block(6, &picture(4, b"back cover")),
            block(2, b"riffapplication data"),
            block(SEEKTABLE, &[0xFF; 18]),
            block(5, &cuesheet(samples.len() as u64 / 2)),
            block(1, &[0; 100]),
        ];
        let mut file = b"fLaC".to_vec();
        for (i, (kind, payload)) in blocks.iter().enumerate() {
            let len = (payload.len() as u32).to_be_bytes();
            let last = if i + 1 == blocks.len() { LAST } else { 0 };
            file.extend_from_slice(&[kind | last, len[1], len[2], len[3]]);
            file.extend_from_slice(payload);
        }
        file.extend_from_slice(frames);
        fs::write(&path, &file).unwrap();
        assert!(handles(&path));

        apply_gain(&path, -6.0).unwrap();
        let out = fs::read(&path).unwrap();
        let kept = blocks_of(&out);
        let kinds: Vec<u8> = kept.iter().map(|(k, _)| *k).collect();
        assert_eq!(kinds, [STREAMINFO, VORBIS_COMMENT, 6, 6, 2, 5, 1 | LAST]);
        assert_eq!(kept[1].1, vorbis(&["TITLE=Bake'n Deck", "ARTIST=A=B"]));
        for (i, j) in [(2, 2), (3, 3), (4, 4), (5, 6), (6, 7)] {
            assert_eq!(kept[i].1, blocks[j].1, "block {i}");
        }

        let gain = 10f64.powf(-6.0 / 20.0);
        let expected: Vec<i64> = samples
            .iter()
            .map(|&s| (s as f64 * gain).round_ties_even() as i64)
            .collect();
        let (decoded, verified) = decode(out, 16);
        assert!(decoded == expected);
        assert_eq!(verified, Some(true));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_id3v2_tag_in_front_stays_without_its_replaygain_frames() {
        let dir = scratch("id3");
        let path = dir.join("id3.flac");
        let samples = music(5000, 1, 24, 48000);
        let flac = flac_bytes(&samples, 48000, 1, 24);
        let txxx = |desc: &str, value: &str| {
            let payload = [&[0u8][..], desc.as_bytes(), &[0], value.as_bytes()].concat();
            [
                &b"TXXX"[..],
                &(payload.len() as u32).to_be_bytes(),
                &[0, 0],
                &payload,
            ]
            .concat()
        };
        let frames = [txxx("REPLAYGAIN_TRACK_GAIN", "-1 dB"), txxx("MOOD", "warm")].concat();
        let size = frames.len() + 20;
        let syncsafe = [
            (size >> 21) as u8 & 0x7F,
            (size >> 14) as u8 & 0x7F,
            (size >> 7) as u8 & 0x7F,
            size as u8 & 0x7F,
        ];
        let tag = [&b"ID3\x03\x00\x00"[..], &syncsafe, &frames, &[0; 20]].concat();
        fs::write(&path, [tag.clone(), flac].concat()).unwrap();
        assert!(handles(&path));

        apply_gain(&path, 3.0).unwrap();
        let out = fs::read(&path).unwrap();
        assert_eq!(&out[..10], &tag[..10]);
        let body = &out[10..tag.len()];
        assert!(!body.windows(11).any(|w| w == b"REPLAYGAIN_"));
        assert!(body.windows(4).any(|w| w == b"MOOD"));
        assert_eq!(&out[tag.len()..tag.len() + 4], b"fLaC");
        let (decoded, verified) = decode(out[tag.len()..].to_vec(), 24);
        assert_eq!(decoded.len(), samples.len());
        assert_eq!(verified, Some(true));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn other_files_are_not_taken() {
        let dir = scratch("other");
        let wav = dir.join("a.flac");
        fs::write(&wav, b"RIFF\0\0\0\0WAVE").unwrap();
        assert!(!handles(&wav));
        let named = dir.join("a.wav");
        fs::write(&named, flac_bytes(&music(10, 2, 16, 44100), 44100, 2, 16)).unwrap();
        assert!(!handles(&named));
        let _ = fs::remove_dir_all(&dir);
    }
}
