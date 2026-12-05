//! Gain on uncompressed WAV and AIFF without a decoder or an encoder (issue
//! #411).
//!
//! The samples in `data` (WAV) or `SSND` (AIFF) are scaled where they lie and
//! every other byte of the file goes out as it came, in its order: `fmt `,
//! `bext`, `cue `, `smpl`, `acid`, `JUNK`, `LIST`, `MARK`, an ID3 tag, and
//! whatever else a DAW or a store wrote. An ffmpeg re-mux kept only what it
//! understood (issues #117, #218). Three chunks describe the level of the
//! audio and are edited in place, each keeping its length: an ID3 tag loses
//! its ReplayGain frames (issue #327), a BWF version 2 `bext` loses its
//! loudness fields ([`wav::bext_without_loudness`]), and a `PEAK` chunk's
//! values are scaled with the audio.
//!
//! The file is read once, front to back, and the audio is never held whole.

use anyhow::{Context, Result};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use super::replaygain;
use super::tags::{self, Chunk};
use super::wav;

/// How one sample is stored.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Sample {
    /// Two's complement in `bytes` bytes, the top `bits` of them significant
    /// (the rest are zero, AIFF's and `WAVE_FORMAT_EXTENSIBLE`'s left
    /// justification). `unsigned` is the 8-bit WAV form, offset by 128.
    Int {
        bytes: usize,
        bits: u32,
        big_endian: bool,
        unsigned: bool,
    },
    /// IEEE float, 4 or 8 bytes.
    Float { bytes: usize, big_endian: bool },
}

impl Sample {
    fn bytes(self) -> usize {
        match self {
            Sample::Int { bytes, .. } | Sample::Float { bytes, .. } => bytes,
        }
    }
}

/// What gets edited in a file, by its place in the file.
#[derive(Debug, PartialEq)]
enum Edit {
    /// The samples: `len` bytes from `start`, whole samples only.
    Audio { start: u64, len: u64 },
    /// An ID3v2 tag in a chunk.
    Id3 { start: u64, len: u64 },
    /// A WAV's `bext`.
    Bext { start: u64, len: u64 },
    /// A `PEAK` chunk.
    Peak { start: u64, len: u64 },
}

impl Edit {
    fn span(&self) -> (u64, u64) {
        match *self {
            Edit::Audio { start, len }
            | Edit::Id3 { start, len }
            | Edit::Bext { start, len }
            | Edit::Peak { start, len } => (start, len),
        }
    }
}

/// A file this module can process: its sample format, byte order for the
/// `PEAK` chunk, and the edits in file order.
#[derive(Debug)]
struct Layout {
    sample: Sample,
    big_endian: bool,
    edits: Vec<Edit>,
}

fn u16_at(b: &[u8], at: usize, big_endian: bool) -> Option<u16> {
    let b: [u8; 2] = b.get(at..at + 2)?.try_into().ok()?;
    Some(if big_endian {
        u16::from_be_bytes(b)
    } else {
        u16::from_le_bytes(b)
    })
}

fn u32_at(b: &[u8], at: usize, big_endian: bool) -> Option<u32> {
    let b: [u8; 4] = b.get(at..at + 4)?.try_into().ok()?;
    Some(if big_endian {
        u32::from_be_bytes(b)
    } else {
        u32::from_le_bytes(b)
    })
}

/// The sample format of a WAV `fmt ` payload: PCM or float, plain or as
/// `WAVE_FORMAT_EXTENSIBLE`. `None` for anything compressed.
fn wav_sample(fmt: &[u8]) -> Option<Sample> {
    let tag = u16_at(fmt, 0, false)?;
    let channels = usize::from(u16_at(fmt, 2, false)?);
    let align = usize::from(u16_at(fmt, 12, false)?);
    let bits = u32::from(u16_at(fmt, 14, false)?);
    let (tag, valid) = if tag == crate::cdjsafe::WAVE_FORMAT_EXTENSIBLE {
        if fmt.get(26..40)? != wav::SUBTYPE_TAIL {
            return None;
        }
        let valid = u32::from(u16_at(fmt, 18, false)?);
        (
            u16_at(fmt, 24, false)?,
            if valid == 0 { bits } else { valid },
        )
    } else {
        (tag, bits)
    };
    if channels == 0 || align % channels != 0 {
        return None;
    }
    let bytes = align / channels;
    match tag {
        wav::PCM if (1..=4).contains(&bytes) && (1..=bytes as u32 * 8).contains(&valid) => {
            Some(Sample::Int {
                bytes,
                bits: valid,
                big_endian: false,
                unsigned: bytes == 1,
            })
        }
        wav::IEEE_FLOAT if matches!(bytes, 4 | 8) => Some(Sample::Float {
            bytes,
            big_endian: false,
        }),
        _ => None,
    }
}

/// The sample format of an AIFF or AIFF-C `COMM` payload. `aifc` is whether
/// the payload carries a compression type. `None` for anything compressed.
fn aiff_sample(comm: &[u8], aifc: bool) -> Option<Sample> {
    let bits = u32::from(u16_at(comm, 6, true)?);
    let int = |bits: u32, big_endian| {
        let bytes = bits.div_ceil(8) as usize;
        (1..=4).contains(&bytes).then_some(Sample::Int {
            bytes,
            bits,
            big_endian,
            unsigned: false,
        })
    };
    if !aifc {
        return int(bits, true);
    }
    match comm.get(18..22)? {
        b"NONE" | b"twos" => int(bits, true),
        b"sowt" => int(bits, false),
        b"in24" => int(24, true),
        b"in32" => int(32, true),
        b"fl32" | b"FL32" => Some(Sample::Float {
            bytes: 4,
            big_endian: true,
        }),
        b"fl64" | b"FL64" => Some(Sample::Float {
            bytes: 8,
            big_endian: true,
        }),
        _ => None,
    }
}

/// The layout of a WAV or AIFF holding uncompressed audio; `None` for any
/// other file, which takes the ffmpeg path.
fn layout(file: &mut File) -> io::Result<Option<Layout>> {
    let mut head = [0u8; 12];
    file.seek(SeekFrom::Start(0))?;
    if file.read_exact(&mut head).is_err() {
        return Ok(None);
    }
    let (big_endian, aifc) = match (&head[..4], &head[8..]) {
        (b"RIFF", b"WAVE") => (false, false),
        (b"FORM", b"AIFF") => (true, false),
        (b"FORM", b"AIFC") => (true, true),
        _ => return Ok(None),
    };
    let table = tags::chunk_table(file, big_endian)?;
    let format_id: &[u8; 4] = if big_endian { b"COMM" } else { b"fmt " };
    let Some(format) = table.iter().find(|c| &c.id == format_id) else {
        return Ok(None);
    };
    let format = format.read(file)?;
    let sample = if big_endian {
        aiff_sample(&format, aifc)
    } else {
        wav_sample(&format)
    };
    let Some(sample) = sample else {
        return Ok(None);
    };

    let mut edits = Vec::new();
    let mut audio = false;
    for chunk in &table {
        let Chunk { id, start, len } = *chunk;
        match &id {
            b"data" if !big_endian && !audio => {
                audio = true;
                edits.push(Edit::Audio {
                    start,
                    len: len - len % sample.bytes() as u64,
                });
            }
            b"SSND" if big_endian && !audio && len >= 8 => {
                audio = true;
                let offset = u64::from(u32_at(&chunk.read(file)?, 0, true).unwrap_or(0));
                let skip = (8 + offset).min(len);
                let len = len - skip;
                edits.push(Edit::Audio {
                    start: start + skip,
                    len: len - len % sample.bytes() as u64,
                });
            }
            b"bext" if !big_endian => edits.push(Edit::Bext { start, len }),
            b"PEAK" => edits.push(Edit::Peak { start, len }),
            id if tags::is_id3_chunk(id) => edits.push(Edit::Id3 { start, len }),
            _ => {}
        }
    }
    Ok(audio.then_some(Layout {
        sample,
        big_endian,
        edits,
    }))
}

/// Whether the file at `path` is a WAV or AIFF that [`apply_gain`] handles.
pub(super) fn handles(path: &Path) -> bool {
    File::open(path)
        .and_then(|mut f| layout(&mut f))
        .is_ok_and(|l| l.is_some())
}

/// Scale every sample in `buf`, which holds whole samples, by `gain`. Integers
/// are rounded to the nearest value (ties to even, as ffmpeg's conversion
/// does) and held within their range; no dither. Floats are scaled as they
/// are, overs included.
fn scale(buf: &mut [u8], sample: Sample, gain: f64) {
    match sample {
        Sample::Int {
            bytes,
            bits,
            big_endian,
            unsigned,
        } => {
            let width = bytes as u32 * 8;
            let shift = width - bits;
            let max = (1i64 << (bits - 1)) - 1;
            let min = -(1i64 << (bits - 1));
            for s in buf.chunks_exact_mut(bytes) {
                let mut raw = 0i64;
                for i in 0..bytes {
                    let b = if big_endian { s[i] } else { s[bytes - 1 - i] };
                    raw = (raw << 8) | i64::from(b);
                }
                let value = if unsigned {
                    raw - 128
                } else {
                    // Sign-extend from the sample's width.
                    (raw << (64 - width)) >> (64 - width)
                } >> shift;
                let out = ((value as f64 * gain).round_ties_even() as i64).clamp(min, max) << shift;
                let out = if unsigned { out + 128 } else { out };
                for i in 0..bytes {
                    let b = (out >> (8 * (bytes - 1 - i))) as u8;
                    if big_endian {
                        s[i] = b;
                    } else {
                        s[bytes - 1 - i] = b;
                    }
                }
            }
        }
        Sample::Float {
            bytes: 4,
            big_endian,
        } => {
            for s in buf.as_chunks_mut::<4>().0 {
                let b = *s;
                let v = if big_endian {
                    f32::from_be_bytes(b)
                } else {
                    f32::from_le_bytes(b)
                };
                let v = (f64::from(v) * gain) as f32;
                s.copy_from_slice(&if big_endian {
                    v.to_be_bytes()
                } else {
                    v.to_le_bytes()
                });
            }
        }
        Sample::Float { big_endian, .. } => {
            for s in buf.as_chunks_mut::<8>().0 {
                let b = *s;
                let v = if big_endian {
                    f64::from_be_bytes(b)
                } else {
                    f64::from_le_bytes(b)
                } * gain;
                s.copy_from_slice(&if big_endian {
                    v.to_be_bytes()
                } else {
                    v.to_le_bytes()
                });
            }
        }
    }
}

/// Scale the peak values of a `PEAK` chunk (version, timestamp, then a value
/// and a position per channel) by `gain`; the positions stay.
fn scale_peak(chunk: &mut [u8], gain: f64, big_endian: bool) {
    for entry in chunk
        .get_mut(8..)
        .unwrap_or_default()
        .as_chunks_mut::<8>()
        .0
    {
        scale(
            &mut entry[..4],
            Sample::Float {
                bytes: 4,
                big_endian,
            },
            gain,
        );
    }
}

/// Bytes of audio handled per read: whole samples, about 1 MiB.
const BLOCK: usize = 1 << 20;

/// Write `src` to `out` with the edits of `layout` applied for `gain_db`.
fn write_scaled(
    src: &mut File,
    out: &mut impl Write,
    layout: &Layout,
    gain_db: f64,
) -> io::Result<()> {
    let gain = 10f64.powf(gain_db / 20.0);
    let end = src.seek(SeekFrom::End(0))?;
    src.seek(SeekFrom::Start(0))?;
    let mut src = BufReader::with_capacity(BLOCK, src);
    let mut pos = 0;
    for edit in &layout.edits {
        let (start, len) = edit.span();
        io::copy(&mut Read::by_ref(&mut src).take(start - pos), out)?;
        match *edit {
            Edit::Audio { .. } => {
                let block = BLOCK - BLOCK % layout.sample.bytes();
                let mut buf = vec![0u8; block];
                let mut left = len;
                while left > 0 {
                    let n = left.min(block as u64) as usize;
                    src.read_exact(&mut buf[..n])?;
                    scale(&mut buf[..n], layout.sample, gain);
                    out.write_all(&buf[..n])?;
                    left -= n as u64;
                }
            }
            _ => {
                let mut payload = vec![0u8; len as usize];
                src.read_exact(&mut payload)?;
                match edit {
                    Edit::Id3 { .. } => {
                        replaygain::strip_id3v2(&mut payload);
                    }
                    Edit::Bext { .. } => payload = wav::bext_without_loudness(payload),
                    _ => scale_peak(&mut payload, gain, layout.big_endian),
                }
                out.write_all(&payload)?;
            }
        }
        pos = start + len;
    }
    io::copy(&mut src.take(end - pos), out)?;
    Ok(())
}

/// Apply `gain_db` to the WAV or AIFF at `path`, which [`handles`] accepted,
/// through a sibling temp file that then takes its place and its permissions
/// (issue #328).
pub(super) fn apply_gain(path: &Path, gain_db: f64) -> Result<()> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("wav");
    let temp = crate::fsname::native(&path.with_extension(format!("tmp.{ext}")));
    let write = || -> Result<()> {
        let mut src = File::open(path)?;
        let layout = layout(&mut src)?.context("not an uncompressed WAV or AIFF")?;
        let mut out = BufWriter::with_capacity(BLOCK, File::create(&temp)?);
        write_scaled(&mut src, &mut out, &layout, gain_db)?;
        out.into_inner().map_err(io::IntoInnerError::into_error)?;
        drop(src);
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
    use std::process::Command;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("baken-pcm-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn int(bytes: usize, bits: u32, big_endian: bool, unsigned: bool) -> Sample {
        Sample::Int {
            bytes,
            bits,
            big_endian,
            unsigned,
        }
    }

    fn scaled(bytes: &[u8], sample: Sample, gain_db: f64) -> Vec<u8> {
        let mut buf = bytes.to_vec();
        scale(&mut buf, sample, 10f64.powf(gain_db / 20.0));
        buf
    }

    #[test]
    fn integers_round_and_stay_in_range() {
        let s16 = int(2, 16, false, false);
        let half = -20.0 * 2f64.log10();
        let le = |v: &[i16]| v.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>();
        assert_eq!(
            scaled(&le(&[1000, -1000, 3, 32767]), s16, half),
            le(&[500, -500, 2, 16384])
        );
        assert_eq!(
            scaled(&le(&[30000, -30000]), s16, 6.0),
            le(&[32767, -32768])
        );
        // 8-bit WAV is unsigned around 128.
        assert_eq!(
            scaled(&[228, 28, 128], int(1, 8, false, true), half),
            [178, 78, 128]
        );
        // 24-bit big-endian (AIFF).
        let be24 = |v: i32| v.to_be_bytes()[1..].to_vec();
        assert_eq!(
            scaled(&be24(-4_000_000), int(3, 24, true, false), half),
            be24(-2_000_000)
        );
    }

    #[test]
    fn left_justified_samples_keep_their_pad_bits_zero() {
        // 20 significant bits in 3 bytes: the low 4 bits stay zero.
        let sample = int(3, 20, false, false);
        let value = (0x7_1235i32 << 4).to_le_bytes();
        let out = scaled(&value[..3], sample, -3.0);
        assert_eq!(out[0] & 0x0F, 0);
        let back = (i32::from_le_bytes([0, out[0], out[1], out[2]]) >> 8) >> 4;
        assert_eq!(
            back,
            (f64::from(0x7_1235) * 10f64.powf(-3.0 / 20.0)).round() as i32
        );
    }

    #[test]
    fn floats_are_scaled_overs_included() {
        let f = |v: f32| v.to_le_bytes();
        let out = scaled(
            &f(1.5),
            Sample::Float {
                bytes: 4,
                big_endian: false,
            },
            6.0,
        );
        let v = f32::from_le_bytes(out.try_into().unwrap());
        assert!((v - 1.5 * 10f32.powf(0.3)).abs() < 1e-6);
    }

    #[test]
    fn formats_are_read_from_fmt_and_comm() {
        let fmt = wav::tests::plain(1, 2, 44100, 24);
        assert_eq!(wav_sample(&fmt), Some(int(3, 24, false, false)));
        assert_eq!(
            wav_sample(&wav::tests::plain(1, 1, 8000, 8)),
            Some(int(1, 8, false, true))
        );
        assert_eq!(
            wav_sample(&wav::tests::plain(3, 2, 96000, 64)),
            Some(Sample::Float {
                bytes: 8,
                big_endian: false
            })
        );
        let mut ext = wav::tests::extensible(&fmt, 3);
        ext[18] = 20;
        assert_eq!(wav_sample(&ext), Some(int(3, 20, false, false)));
        assert_eq!(wav_sample(&wav::tests::plain(2, 2, 44100, 4)), None);

        let comm = |bits: u16, compression: &[u8]| {
            let mut c = vec![0, 2, 0, 0, 0, 1];
            c.extend_from_slice(&bits.to_be_bytes());
            c.extend_from_slice(&[0x40, 0x0E, 0xAC, 0x44, 0, 0, 0, 0, 0, 0]);
            c.extend_from_slice(compression);
            c
        };
        assert_eq!(
            aiff_sample(&comm(16, b""), false),
            Some(int(2, 16, true, false))
        );
        assert_eq!(
            aiff_sample(&comm(20, b""), false),
            Some(int(3, 20, true, false))
        );
        assert_eq!(
            aiff_sample(&comm(16, b"sowt"), true),
            Some(int(2, 16, false, false))
        );
        assert_eq!(
            aiff_sample(&comm(24, b"in24"), true),
            Some(int(3, 24, true, false))
        );
        assert_eq!(
            aiff_sample(&comm(32, b"fl32"), true),
            Some(Sample::Float {
                bytes: 4,
                big_endian: true
            })
        );
        assert_eq!(aiff_sample(&comm(16, b"ulaw"), true), None);
    }

    /// A RIFF or FORM file from its chunks, pad bytes added.
    fn container(big_endian: bool, form: &[u8; 4], chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let len = |n: usize| {
            if big_endian {
                (n as u32).to_be_bytes()
            } else {
                (n as u32).to_le_bytes()
            }
        };
        let mut body = form.to_vec();
        for (id, payload) in chunks {
            body.extend_from_slice(*id);
            body.extend_from_slice(&len(payload.len()));
            body.extend_from_slice(payload);
            if payload.len() % 2 == 1 {
                body.push(0);
            }
        }
        let magic: &[u8] = if big_endian { b"FORM" } else { b"RIFF" };
        [magic, &len(body.len()), &body].concat()
    }

    /// An ID3v2.3 tag with a title and a ReplayGain `TXXX`, plus padding.
    fn id3_with_replaygain() -> Vec<u8> {
        let frame = |id: &[u8], payload: &[u8]| {
            [id, &(payload.len() as u32).to_be_bytes(), &[0, 0], payload].concat()
        };
        let frames = [
            frame(b"TIT2", b"\x00Bake'n Deck"),
            frame(b"TXXX", b"\x00REPLAYGAIN_TRACK_GAIN\x00-6.20 dB"),
        ]
        .concat();
        let size = frames.len() + 16;
        let mut tag = b"ID3\x03\x00\x00".to_vec();
        tag.extend((0..4).rev().map(|i| ((size >> (7 * i)) & 0x7F) as u8));
        tag.extend_from_slice(&frames);
        tag.resize(10 + size, 0);
        tag
    }

    fn run(path: &Path, gain_db: f64) {
        assert!(handles(path));
        apply_gain(path, gain_db).unwrap();
    }

    #[test]
    fn a_wav_keeps_every_chunk_and_only_its_level_changes() {
        let dir = scratch("wav");
        let path = dir.join("track.wav");
        let samples: Vec<i16> = (0..999).map(|i| (i * 31 % 20000 - 10000) as i16).collect();
        let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut bext = vec![0u8; 602];
        bext[..4].copy_from_slice(b"desc");
        bext[346] = 2;
        bext[412..414].copy_from_slice(&(-1400i16).to_le_bytes());
        let peak = [
            &1u32.to_le_bytes()[..],
            &0u32.to_le_bytes(),
            &0.5f32.to_le_bytes(),
            &77u32.to_le_bytes(),
        ]
        .concat();
        let chunks: Vec<(&[u8; 4], Vec<u8>)> = vec![
            (b"fmt ", wav::tests::plain(1, 1, 44100, 16)),
            (b"bext", bext.clone()),
            (b"JUNK", vec![0; 28]),
            (b"PEAK", peak),
            (b"cue ", vec![1; 28]),
            (b"data", data),
            (b"smpl", vec![2; 36]),
            (b"acid", vec![3; 24]),
            (b"odd!", vec![4; 5]),
            (b"LIST", b"INFOINAM\x05\x00\x00\x00Bake\x00\x00".to_vec()),
            (b"id3 ", id3_with_replaygain()),
        ];
        let original = container(false, b"WAVE", &chunks);
        fs::write(&path, &original).unwrap();

        run(&path, -6.0);
        let after = fs::read(&path).unwrap();
        assert_eq!(after.len(), original.len());

        let mut file = File::open(&path).unwrap();
        let table = tags::chunk_table(&mut file, false).unwrap();
        let ids: Vec<_> = table.iter().map(|c| c.id).collect();
        assert_eq!(ids, chunks.iter().map(|(id, _)| **id).collect::<Vec<_>>());
        for (chunk, (id, before)) in table.iter().zip(&chunks) {
            let now = chunk.read(&mut file).unwrap();
            match *id {
                b"data" => {
                    let g = 10f64.powf(-6.0 / 20.0);
                    for (i, s) in now.as_chunks::<2>().0.iter().enumerate() {
                        let v = i16::from_le_bytes([s[0], s[1]]);
                        assert_eq!(v, (f64::from(samples[i]) * g).round_ties_even() as i16);
                    }
                }
                b"bext" => assert_eq!(now, wav::bext_without_loudness(bext.clone())),
                b"PEAK" => {
                    let v = f32::from_le_bytes(now[8..12].try_into().unwrap());
                    assert!((v - 0.5 * 10f32.powf(-0.3)).abs() < 1e-6);
                    assert_eq!(now[12..], 77u32.to_le_bytes());
                }
                b"id3 " => {
                    assert_eq!(now.len(), before.len());
                    assert!(now.windows(4).any(|w| w == b"TIT2"));
                    assert!(!now.windows(10).any(|w| w == b"REPLAYGAIN"));
                }
                _ => assert_eq!(&now, before, "{}", String::from_utf8_lossy(*id)),
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_aiff_scales_only_the_ssnd_samples_after_its_offset() {
        let dir = scratch("aiff");
        let path = dir.join("track.aif");
        let mut comm = vec![0, 1, 0, 0, 0, 3, 0, 24];
        comm.extend_from_slice(&[0x40, 0x0E, 0xAC, 0x44, 0, 0, 0, 0, 0, 0]);
        let mut ssnd = [&4u32.to_be_bytes()[..], &0u32.to_be_bytes(), b"skip"].concat();
        for v in [4_000_000i32, -4_000_000, 1] {
            ssnd.extend_from_slice(&v.to_be_bytes()[1..]);
        }
        ssnd.push(0x99); // a stray byte that is not a whole sample
        let original = container(
            true,
            b"AIFF",
            &[
                (b"COMM", comm),
                (b"MARK", vec![5; 12]),
                (b"SSND", ssnd),
                (b"ID3 ", id3_with_replaygain()),
            ],
        );
        fs::write(&path, &original).unwrap();

        run(&path, -20.0 * 2f64.log10());
        let after = fs::read(&path).unwrap();
        let at = original.windows(4).position(|w| w == b"skip").unwrap() + 4;
        assert_eq!(after[..at], original[..at]);
        let expect: Vec<u8> = [2_000_000i32, -2_000_000, 0]
            .iter()
            .flat_map(|v| v.to_be_bytes()[1..].to_vec())
            .collect();
        assert_eq!(after[at..at + 9], expect[..]);
        assert_eq!(after[at + 9], 0x99);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compressed_and_unknown_files_are_left_to_ffmpeg() {
        let dir = scratch("other");
        let adpcm = dir.join("adpcm.wav");
        let mut fmt = wav::tests::plain(1, 2, 44100, 4);
        fmt[0] = 2;
        fs::write(
            &adpcm,
            container(false, b"WAVE", &[(b"fmt ", fmt), (b"data", vec![0; 8])]),
        )
        .unwrap();
        assert!(!handles(&adpcm));
        let flac = dir.join("x.flac");
        fs::write(&flac, b"fLaC\0\0\0\x22").unwrap();
        assert!(!handles(&flac));
        let rf64 = dir.join("big.wav");
        fs::write(&rf64, b"RF64\xff\xff\xff\xffWAVE").unwrap();
        assert!(!handles(&rf64));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The samples of a file [`layout`] reads, as integers or floats.
    fn samples(path: &Path) -> Vec<f64> {
        let mut file = File::open(path).unwrap();
        let layout = layout(&mut file).unwrap().unwrap();
        let Edit::Audio { start, len } = layout
            .edits
            .iter()
            .find(|e| matches!(e, Edit::Audio { .. }))
            .unwrap()
        else {
            unreachable!()
        };
        let mut buf = vec![0u8; *len as usize];
        file.seek(SeekFrom::Start(*start)).unwrap();
        file.read_exact(&mut buf).unwrap();
        match layout.sample {
            Sample::Int {
                bytes,
                bits,
                big_endian,
                unsigned,
            } => buf
                .chunks_exact(bytes)
                .map(|s| {
                    let mut raw = 0i64;
                    for i in 0..bytes {
                        raw = (raw << 8)
                            | i64::from(if big_endian { s[i] } else { s[bytes - 1 - i] });
                    }
                    let w = bytes as u32 * 8;
                    let v = if unsigned {
                        raw - 128
                    } else {
                        (raw << (64 - w)) >> (64 - w)
                    };
                    (v >> (w - bits)) as f64
                })
                .collect(),
            Sample::Float {
                bytes: 4,
                big_endian,
            } => buf
                .as_chunks::<4>()
                .0
                .iter()
                .map(|s| {
                    let b = *s;
                    f64::from(if big_endian {
                        f32::from_be_bytes(b)
                    } else {
                        f32::from_le_bytes(b)
                    })
                })
                .collect(),
            Sample::Float { .. } => unreachable!(),
        }
    }

    /// Parity with the ffmpeg path of 4.17.0 (`-af volume`) for every format
    /// ffmpeg writes: within one step of the last bit, and exact for float.
    /// Needs ffmpeg on `PATH`; returns early without it.
    #[test]
    fn matches_the_ffmpeg_path_within_one_lsb() {
        let ffmpeg = |args: &[&str]| {
            Command::new("ffmpeg")
                .args(["-nostdin", "-v", "error", "-y"])
                .args(args)
                .status()
                .is_ok_and(|s| s.success())
        };
        let dir = scratch("parity");
        let cases = [
            ("s16.wav", "pcm_s16le", 1.0),
            ("s24.wav", "pcm_s24le", 1.0),
            ("u8.wav", "pcm_u8", 1.0),
            ("f32.wav", "pcm_f32le", 1e-6),
            ("s16.aiff", "pcm_s16be", 1.0),
            ("s24.aiff", "pcm_s24be", 1.0),
        ];
        for gain in [-3.7, 4.2] {
            for (name, codec, tolerance) in cases {
                let src = dir.join(name);
                let made = ffmpeg(&[
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=997:duration=1:sample_rate=48000",
                    "-af",
                    "volume=-9dB",
                    "-ac",
                    "2",
                    "-c:a",
                    codec,
                    src.to_str().unwrap(),
                ]);
                if !made {
                    eprintln!("ffmpeg not available, skipping");
                    let _ = fs::remove_dir_all(&dir);
                    return;
                }
                let theirs = dir.join(format!("ffmpeg-{name}"));
                assert!(ffmpeg(&[
                    "-i",
                    src.to_str().unwrap(),
                    "-af",
                    &format!("volume={gain}dB"),
                    "-c:a",
                    codec,
                    theirs.to_str().unwrap(),
                ]));
                run(&src, gain);
                let (ours, theirs) = (samples(&src), samples(&theirs));
                assert_eq!(ours.len(), theirs.len(), "{name}");
                let worst = ours
                    .iter()
                    .zip(&theirs)
                    .map(|(a, b)| (a - b).abs())
                    .fold(0.0, f64::max);
                assert!(worst <= tolerance, "{name} at {gain} dB: off by {worst}");
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
