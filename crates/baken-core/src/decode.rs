//! In-process decoding with symphonia, shared by the headroom measurement and
//! baken-export's generated analysis.

use anyhow::anyhow;
use std::fs::File;
use std::io::{Seek, SeekFrom};
use symphonia::core::codecs::audio::well_known::{CODEC_ID_AAC, CODEC_ID_MP3};
use symphonia::core::codecs::audio::{AudioCodecId, AudioDecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

use crate::headroom::{Codec, DecodeErrors};
use crate::{Error, Result};

/// Decode the default audio track of `file`, handing every decoded buffer to
/// `sink` as interleaved f32 with its sample rate and channel count, and return
/// the codec, with the packets that did not decode. `extension` is a hint for the format probe. Rate and channel
/// count come from the decoded buffers rather than the container, since AAC
/// parameters may not name a channel layout at all. Fails when they change
/// mid-file or when nothing decodes. A packet that fails to decode comes out as
/// the silence it lasts, so that the audio after it keeps its place against
/// the grid and the cues (issue #467).
///
/// The audio is on the timeline rekordbox and the players use, so that
/// waveforms made from it line up with their grids and cues (issue #374): an
/// MP3 keeps the encoder and decoder delay that a gapless decoder would cut,
/// and a `Xing` or `Info` header frame counts as a frame of silence when
/// rekordbox decodes it (its channel mode is the next frame's, issue #400). AAC keeps its priming, which symphonia does not cut either.
pub fn decode_with(
    file: File,
    extension: Option<&str>,
    sink: impl FnMut(&[f32], u32, usize),
) -> Result<(Codec, Option<DecodeErrors>)> {
    decode(file, extension, sink).map_err(Error::from)
}

/// [`decode_with`] for the crate's own callers, which work in `anyhow`.
pub(crate) fn decode(
    file: File,
    extension: Option<&str>,
    sink: impl FnMut(&[f32], u32, usize),
) -> anyhow::Result<(Codec, Option<DecodeErrors>)> {
    decode_from(file, extension, true, sink)
}

/// [`decode`], with an MP3's played header frame in front as silence only
/// when `header_frame` says so. The transcode leaves it out and counts it in
/// the shift it reports instead, as ffmpeg's decode did (issue #415).
pub(crate) fn decode_from(
    mut file: File,
    extension: Option<&str>,
    header_frame: bool,
    mut sink: impl FnMut(&[f32], u32, usize),
) -> anyhow::Result<(Codec, Option<DecodeErrors>)> {
    let header_lead = header_frame
        .then(|| crate::cdjsafe::lead_samples(&mut file))
        .flatten();
    file.seek(SeekFrom::Start(0))?;
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = extension {
        hint.with_extension(ext);
    }
    let mut format = symphonia::default::get_probe().probe(
        &hint,
        stream,
        FormatOptions::default(),
        MetadataOptions::default(),
    )?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| anyhow!("no audio track"))?;
    let track_id = track.id;
    let time_base = track.time_base;
    let params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or_else(|| anyhow!("no audio codec parameters"))?
        .clone();
    let codec = codec_from_id(params.codec);
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default().gapless(false))?;
    let mut lead = match codec {
        Codec::Mp3 => header_lead.unwrap_or(0) as usize,
        _ => 0,
    };

    let mut spec: Option<(u32, usize)> = None;
    let mut buf: Vec<f32> = Vec::new();
    let mut frames = 0u64;
    let mut errors: Option<DecodeErrors> = None;
    // Seconds of packets that did not decode, owed as silence until the next
    // one that does: the rate and channel count may not be known before.
    let mut lost = 0.0;
    while let Some(packet) = format.next_packet()? {
        if packet.track_id != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(e @ SymphoniaError::ResetRequired) => return Err(e.into()),
            // Malformed data, a bit reader running off the packet, or a
            // feature the stream has no business using: the packet is
            // damaged (issue #223; the reported AAC hit all three). A stream
            // that never decodes still fails below, so the files this
            // decoder cannot handle at all still go to the fallback.
            Err(_) => {
                let first_at = spec.map_or(0.0, |(rate, _)| frames as f64 / f64::from(rate));
                // The trimmed parts count: the decoder is not gapless.
                let ticks = packet.dur.get() + packet.trim_start.get() + packet.trim_end.get();
                lost += time_base.map_or(0.0, |tb| {
                    ticks as f64 * f64::from(tb.numer.get()) / f64::from(tb.denom.get())
                });
                errors
                    .get_or_insert(DecodeErrors {
                        count: 0,
                        first_at: Some(first_at),
                    })
                    .count += 1;
                continue;
            }
        };
        let current = (decoded.spec().rate(), decoded.spec().channels().count());
        match spec {
            Some(s) if s != current => return Err(anyhow!("stream parameters changed mid-file")),
            Some(_) => {}
            None => spec = Some(current),
        }
        if lead > 0 {
            sink(&vec![0.0; lead * current.1], current.0, current.1);
            frames += lead as u64;
            lead = 0;
        }
        if lost > 0.0 {
            silence(lost, current, &mut frames, &mut sink);
            lost = 0.0;
        }
        buf.clear();
        decoded.copy_to_vec_interleaved(&mut buf);
        frames += (buf.len() / current.1) as u64;
        sink(&buf, current.0, current.1);
    }
    let spec = spec.ok_or_else(|| anyhow!("no audio decoded"))?;
    if lost > 0.0 {
        silence(lost, spec, &mut frames, &mut sink);
    }
    Ok((codec, errors))
}

/// Hand `sink` that many seconds of silence, a packet's worth at a time.
fn silence(
    seconds: f64,
    (rate, channels): (u32, usize),
    frames: &mut u64,
    sink: &mut impl FnMut(&[f32], u32, usize),
) {
    let mut left = (seconds * f64::from(rate)).round() as usize;
    let zeros = vec![0.0; 1152 * channels];
    *frames += left as u64;
    while left > 0 {
        let n = left.min(1152);
        sink(&zeros[..n * channels], rate, channels);
        left -= n;
    }
}

fn codec_from_id(id: AudioCodecId) -> Codec {
    if id == CODEC_ID_MP3 {
        Codec::Mp3
    } else if id == CODEC_ID_AAC {
        Codec::Aac
    } else {
        Codec::Lossless
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::Path;

    /// Minimal 16-bit PCM WAV: 44-byte header plus interleaved samples.
    pub(crate) fn write_wav(path: &Path, rate: u32, channels: u16, samples: &[i16]) {
        let data_len = (samples.len() * 2) as u32;
        let mut bytes = Vec::with_capacity(44 + data_len as usize);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
        bytes.extend_from_slice(&(channels * 2).to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        for s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn decodes_a_generated_wav() {
        let path = std::env::temp_dir().join(format!("baken-decode-{}.wav", std::process::id()));
        let samples: Vec<i16> = (0..44100)
            .flat_map(|i| {
                let v = ((i as f64 * 0.05).sin() * 16000.0) as i16;
                [v, v]
            })
            .collect();
        write_wav(&path, 44100, 2, &samples);
        let mut decoded = Vec::new();
        let mut spec = (0, 0);
        let codec = decode_with(
            File::open(&path).unwrap(),
            Some("wav"),
            |chunk, rate, ch| {
                spec = (rate, ch);
                decoded.extend_from_slice(chunk);
            },
        )
        .unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!((codec, spec), ((Codec::Lossless, None), (44100, 2)));
        assert_eq!(decoded.len(), 88200);
        assert!((decoded[2 * 10] - (0.5f64.sin() * 16000.0) as i16 as f32 / 32768.0).abs() < 1e-6);
    }

    #[test]
    fn codec_comes_from_the_decoded_stream_not_the_extension() {
        use symphonia::core::codecs::audio::well_known::{
            CODEC_ID_ALAC, CODEC_ID_FLAC, CODEC_ID_PCM_S24LE,
        };
        assert_eq!(codec_from_id(CODEC_ID_MP3), Codec::Mp3);
        assert_eq!(codec_from_id(CODEC_ID_AAC), Codec::Aac);
        assert_eq!(codec_from_id(CODEC_ID_ALAC), Codec::Lossless);
        assert_eq!(codec_from_id(CODEC_ID_FLAC), Codec::Lossless);
        assert_eq!(codec_from_id(CODEC_ID_PCM_S24LE), Codec::Lossless);
    }
}
