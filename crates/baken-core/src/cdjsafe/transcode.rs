use anyhow::{anyhow, bail, Context, Result};
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use super::lame::{self, Encoder};
use super::resample::Resampler;
use super::source::{probe, SourceInfo};
use super::tags;
use crate::headroom::DecodeErrors;

/// The CDJ-safe output profile (locked in issue #40): 320 kbps CBR MP3 @ 44.1 kHz,
/// ID3v2.3, soxr very-high resampling, channels preserved.
pub const SAFE_BITRATE_KBPS: u32 = 320;
pub const SAFE_SAMPLE_RATE: u32 = 44100;

/// Samples at 44.1 kHz that rekordbox and the players hear before the first
/// sample encoded into an MP3 here: LAME's encoder delay (576), the
/// decoder's (529), and the `Info` header frame in front, which they decode
/// as a frame of silence (1152). Measured on 2026-11-23 against rekordbox 7's
/// own waveforms (issue #374). That frame only plays when its channel mode is
/// the audio's, which LAME and ffmpeg 9.1 write and ffmpeg 9.0 and older do
/// not, so [`transcode`] makes it so (issue #400).
const OUTPUT_LEAD: i64 = 576 + 529 + 1152;

/// ID3 `TXXX` frame in which [`transcode`] notes how many samples later than
/// its source the MP3 plays (issue #374), for [`shift_of`].
const MARK_KEY: &str = "BAKEN_CDJSAFE";

/// Samples at 44.1 kHz by which the MP3 plays later than its source, as
/// rekordbox and the players hear both. The source is decoded with the
/// encoder delay and priming rekordbox keeps too (an MP3's LAME delay, AAC
/// priming), so the source's own lead is only an MP3's header frame when
/// rekordbox plays it, `header` samples at `sample_rate`. Negative when that
/// frame is longer than the new lead (MPEG-2.5).
fn lag(sample_rate: u32, header: Option<u32>) -> i64 {
    let lead = f64::from(header.unwrap_or(0)) / f64::from(sample_rate.max(1));
    OUTPUT_LEAD - (lead * f64::from(SAFE_SAMPLE_RATE)).round() as i64
}

/// [`lag`] for `src`, which [`probe`] described as `info`.
fn source_lag(src: &Path, info: &SourceInfo) -> i64 {
    let header = (info.codec == "mp3")
        .then(|| std::fs::File::open(src).ok())
        .flatten()
        .and_then(|mut f| super::lead_samples(&mut f));
    lag(info.sample_rate, header)
}

/// The seconds [`transcode`] would report for `src` today, without
/// transcoding, so that a transcode made earlier can be checked against its
/// note: issue #400 changed which MP3 sources lead by a header frame.
pub fn shift_for(src: &Path, info: &SourceInfo) -> f64 {
    source_lag(src, info).max(0) as f64 / f64::from(SAFE_SAMPLE_RATE)
}

/// The audio filter that fills a packet the decoder rejected with silence
/// (`async=1`, by its timestamps; it changes nothing where there is no gap),
/// resamples to 44.1 kHz (`resampler`, empty for
/// ffmpeg's default), counts time from the first sample (the delay kept by
/// `skip_manual` starts before zero), and puts `silence` samples before the
/// audio.
fn audio_filter(resampler: &str, silence: i64) -> String {
    let base = format!(
        "aresample=async=1:min_hard_comp=0.005,aresample={SAFE_SAMPLE_RATE}{resampler},asetpts=N/SR/TB"
    );
    match silence {
        n if n > 0 => format!("{base},adelay=delays={n}S:all=1"),
        _ => base,
    }
}

/// Seconds by which the MP3 at `path` plays later than the source
/// [`transcode`] made it of, read from the note in its ID3v2 tag; `None` for
/// any other file, an MP3 from before the note among them.
pub fn shift_of(path: &Path) -> Option<f64> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 10];
    file.read_exact(&mut head).ok()?;
    if &head[..3] != b"ID3" {
        return None;
    }
    let size = head[6..10]
        .iter()
        .fold(0u64, |acc, &b| (acc << 7) | u64::from(b & 0x7F));
    let mut tag = Vec::new();
    file.take(size).read_to_end(&mut tag).ok()?;
    let key = format!("{MARK_KEY}\0");
    let at = tag.windows(key.len()).position(|w| w == key.as_bytes())? + key.len();
    let digits = tag[at..].iter().take_while(|b| b.is_ascii_digit()).count();
    let samples: u32 = std::str::from_utf8(&tag[at..at + digits])
        .ok()?
        .parse()
        .ok()?;
    Some(f64::from(samples) / f64::from(SAFE_SAMPLE_RATE))
}

/// Whether an MP3 can be written on this machine: LAME's library loads, or
/// ffmpeg, the fallback, runs.
pub fn check_encoder() -> crate::Result<()> {
    let Err(why) = lame::lame_version() else {
        return Ok(());
    };
    if crate::check_ffmpeg().is_ok() {
        return Ok(());
    }
    Err(crate::Error::Other(anyhow!(
        "No MP3 encoder: {why}. baken writes MP3 with LAME; install it \
         (`brew install lame`, `apt install libmp3lame0`, `dnf install lame-libs`, \
         `pacman -S lame`) and run again."
    )))
}

/// What [`transcode`] made.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Transcoded {
    /// Seconds by which the MP3 plays later than its source.
    pub shift: f64,
    /// Packets of the source that did not decode; the MP3 is silent there
    /// and keeps its timing (issue #467).
    pub errors: Option<DecodeErrors>,
}

/// Re-encode `src` to the CDJ-safe profile at `dst`: decoded in-process,
/// resampled to 44.1 kHz when it is at another rate, and encoded by LAME
/// (issue #415). ffmpeg, when it is installed, takes the sources this cannot
/// decode whole (HE-AAC, more than two channels, a format symphonia does not
/// read) and every source when LAME's library is not found.
///
/// [`Transcoded::shift`] is by how much the MP3 plays later than `src`, on the
/// timeline rekordbox and the players use: they decode an MP3 without cutting
/// the encoder delay its LAME header states and play the header frame as
/// silence, which comes to 51 ms for most sources and 25 ms for an MP3 whose
/// own header frame rekordbox plays (issue #400). The caller moves the source's cues, grid
/// and waveforms by that much; every sample of the source is kept (issue
/// #374). Only an MPEG-2.5 source with a played header frame would come out early
/// instead; it gets that much silence in front and a shift of 0.
pub fn transcode(src: &Path, dst: &Path) -> Result<Transcoded> {
    let info = probe(src)?;
    let lag = source_lag(src, &info);
    let (shift, silence) = (lag.max(0), (-lag).max(0));
    let errors = match natively(src, dst, &info, shift, silence) {
        Ok(errors) => errors,
        Err(Native::Failed(e)) => {
            let _ = std::fs::remove_file(dst);
            return Err(e);
        }
        Err(Native::Unsupported(why)) => {
            let _ = std::fs::remove_file(dst);
            with_ffmpeg(src, dst, shift, silence, &why)?
        }
    };
    super::match_header_frame(dst)
        .with_context(|| format!("writing the header frame of {}", dst.display()))?;
    Ok(Transcoded {
        shift: shift as f64 / f64::from(SAFE_SAMPLE_RATE),
        errors,
    })
}

/// Why [`natively`] made no MP3.
enum Native {
    /// Not something it does; ffmpeg may.
    Unsupported(String),
    Failed(anyhow::Error),
}

impl From<std::io::Error> for Native {
    fn from(e: std::io::Error) -> Self {
        Native::Failed(e.into())
    }
}

/// The encoder and what stands before it, set up from the first decoded
/// buffer, which is where the rate and channel count are known.
struct Stage {
    resampler: Option<Resampler>,
    encoder: Encoder,
    planes: Vec<Vec<f32>>,
}

impl Stage {
    fn new(rate: u32, channels: usize) -> std::result::Result<Self, Native> {
        if channels > 2 {
            return Err(Native::Unsupported(format!("{channels} channels")));
        }
        let unsupported = |e: anyhow::Error| Native::Unsupported(e.to_string());
        let resampler = match rate {
            SAFE_SAMPLE_RATE => None,
            _ => Some(Resampler::new(rate, SAFE_SAMPLE_RATE, channels).map_err(unsupported)?),
        };
        Ok(Self {
            resampler,
            encoder: Encoder::new(channels).map_err(unsupported)?,
            planes: vec![Vec::new(); channels],
        })
    }

    fn encode(&mut self, out: &mut impl Write) -> Result<()> {
        for plane in &mut self.planes {
            plane.iter_mut().for_each(|s| *s *= lame::FULL_SCALE);
        }
        let (left, right) = (&self.planes[0], &self.planes[self.planes.len() - 1]);
        self.encoder.encode(left, right, out)
    }

    fn silence(&mut self, samples: usize, out: &mut impl Write) -> Result<()> {
        for plane in &mut self.planes {
            plane.clear();
            plane.resize(samples, 0.0);
        }
        self.encode(out)
    }

    fn push(&mut self, interleaved: &[f32], out: &mut impl Write) -> Result<()> {
        let channels = self.planes.len();
        self.planes.iter_mut().for_each(Vec::clear);
        match &mut self.resampler {
            Some(r) => r.push(interleaved, &mut self.planes),
            None => {
                for (c, plane) in self.planes.iter_mut().enumerate() {
                    plane.extend(interleaved.iter().skip(c).step_by(channels));
                }
            }
        }
        self.encode(out)
    }

    /// Write what is left and return LAME's `Info` frame.
    fn finish(mut self, out: &mut impl Write) -> Result<Vec<u8>> {
        self.planes.iter_mut().for_each(Vec::clear);
        if let Some(r) = &mut self.resampler {
            r.finish(&mut self.planes);
            self.encode(out)?;
        }
        self.encoder.finish(out)
    }
}

/// [`transcode`] without ffmpeg: `shift` goes into the note, `silence`
/// samples before the audio.
fn natively(
    src: &Path,
    dst: &Path,
    info: &SourceInfo,
    shift: i64,
    silence: i64,
) -> std::result::Result<Option<DecodeErrors>, Native> {
    if let Err(why) = lame::lame_version() {
        return Err(Native::Unsupported(why.to_string()));
    }
    // symphonia decodes only the AAC core of HE-AAC: half the band (#268).
    if info
        .profile
        .as_deref()
        .is_some_and(|p| p.starts_with("HE-AAC"))
    {
        return Err(Native::Unsupported("HE-AAC".into()));
    }
    let source = File::open(src)?;
    let tag = tags::tag(src, &info.container, (MARK_KEY, &shift.to_string())).bytes();
    let created = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(dst)?;
    let mut out = BufWriter::new(created);
    out.write_all(&tag)?;

    let mut stage: Option<Stage> = None;
    let mut stopped: Option<Native> = None;
    let extension = src.extension().and_then(|e| e.to_str());
    let decoded = crate::decode::decode_from(source, extension, false, |buf, rate, channels| {
        if stopped.is_some() {
            return;
        }
        let step = (|| {
            if stage.is_none() {
                let mut new = Stage::new(rate, channels)?;
                new.silence(silence as usize, &mut out)
                    .map_err(Native::Failed)?;
                stage = Some(new);
            }
            let stage = stage.as_mut().expect("set above");
            stage.push(buf, &mut out).map_err(Native::Failed)
        })();
        stopped = step.err();
    });
    if let Some(why) = stopped {
        return Err(why);
    }
    let errors = match decoded {
        Ok((_, errors)) => errors,
        Err(e) => return Err(Native::Unsupported(format!("{e:#}"))),
    };
    if let Some(e) = errors.filter(|e| e.count > MAX_DECODE_ERRORS) {
        return Err(Native::Failed(anyhow!(
            "{} packets of {} do not decode: the audio is damaged or encrypted, \
             so an MP3 made from it would not be the track",
            e.count,
            src.display()
        )));
    }
    let Some(stage) = stage else {
        return Err(Native::Unsupported("no audio decoded".into()));
    };
    let frame = stage.finish(&mut out).map_err(Native::Failed)?;
    let mut file = out
        .into_inner()
        .map_err(|e| Native::Failed(e.into_error().into()))?;
    // LAME's stream opens with an empty frame the size of the `Info` frame;
    // the audio's first frame follows it.
    let mut next = [0u8; 2];
    file.seek(SeekFrom::Start((tag.len() + frame.len()) as u64))?;
    file.read_exact(&mut next)?;
    if next[0] != 0xFF || next[1] & 0xE0 != 0xE0 {
        return Err(Native::Failed(anyhow!(
            "LAME's Info frame does not fit the place left for it"
        )));
    }
    file.seek(SeekFrom::Start(tag.len() as u64))?;
    file.write_all(&frame)?;
    Ok(errors)
}

/// [`transcode`] through ffmpeg, for a source the native path left for
/// `why`: `-flags2 +skip_manual` keeps the delay and priming the native
/// decode keeps. Metadata is carried over (`-map_metadata 0`) and written as
/// ID3v2.3; front-cover artwork is kept, re-encoded to JPEG and capped at
/// 500×500.
fn with_ffmpeg(
    src: &Path,
    dst: &Path,
    shift: i64,
    silence: i64,
    why: &str,
) -> Result<Option<DecodeErrors>> {
    // Preferred: soxr very-high resampling. Not every ffmpeg build has
    // libsoxr, so fall back to the default swresample on failure.
    let resamplers = [":resampler=soxr:precision=28", ""];

    let mut last_err = String::new();
    for resampler in resamplers {
        let mut cmd = crate::tools::ffmpeg();
        cmd.args(["-y", "-nostdin", "-flags2", "+skip_manual", "-i"])
            .arg(src)
            .args(["-map", "0:a:0", "-map", "0:v:0?"])
            .args(["-c:a", "libmp3lame", "-b:a", "320k", "-ar", "44100"])
            .args(["-af", &audio_filter(resampler, silence)])
            .args(["-c:v", "mjpeg", "-q:v", "2"])
            .args([
                "-vf",
                "scale='min(500,iw)':'min(500,ih)':force_original_aspect_ratio=decrease",
            ])
            .args(["-disposition:v", "attached_pic"])
            .args(["-map_metadata", "0", "-id3v2_version", "3", "-f", "mp3"])
            .arg("-metadata")
            .arg(format!("{MARK_KEY}={shift}"))
            .arg(dst);

        let output = cmd.output().map_err(|_| {
            anyhow!(
                "{} is not converted without ffmpeg ({why}), and ffmpeg was not found",
                src.display()
            )
        })?;

        let stderr = String::from_utf8_lossy(&output.stderr);
        if output.status.success() {
            let errors = decode_errors(&stderr);
            if errors <= MAX_DECODE_ERRORS {
                return Ok((errors > 0).then_some(DecodeErrors {
                    count: errors,
                    first_at: None,
                }));
            }
            let _ = std::fs::remove_file(dst);
            bail!(
                "ffmpeg reported {errors} decoding errors for {}: the audio is damaged or encrypted, \
                 so an MP3 made from it would not be the track",
                src.display()
            );
        }
        let _ = std::fs::remove_file(dst);
        let lines: Vec<&str> = stderr.lines().collect();
        last_err = lines[lines.len().saturating_sub(4)..].join("\n");
    }

    Err(anyhow!(
        "ffmpeg transcode failed for {} ({why}):\n{}",
        src.display(),
        last_err
    ))
}

/// A few bad frames in an old rip are tolerated: they become silence, the
/// rest stays in place, and the report names the track. Hundreds mean noise decoded from a damaged or encrypted stream,
/// which is what an AAC with corrupt audio data gave through ffmpeg in the
/// rbxport comparison (1,667 errors, 334 s of noise from 373 s).
const MAX_DECODE_ERRORS: u32 = 10;

/// Lines in ffmpeg's log that report a packet it could not decode.
fn decode_errors(stderr: &str) -> u32 {
    stderr
        .lines()
        .filter(|l| {
            l.contains("Error submitting packet to decoder")
                || l.contains("Error while decoding stream")
        })
        .count() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How much later than its source the MP3 plays (issue #374): the new
    /// MP3's whole lead, less a header frame the source already played as
    /// silence.
    #[test]
    fn lag_follows_the_source_lead() {
        assert_eq!(lag(44100, None), 2257);
        assert_eq!(lag(48000, None), 2257);
        assert_eq!(lag(44100, Some(1152)), 1105);
        assert_eq!(lag(48000, Some(1152)), 1199);
        assert_eq!(lag(22050, Some(576)), 1105);
        // MPEG-2.5: one frame is longer than the new lead
        assert_eq!(lag(8000, Some(576)), -918);
    }

    #[test]
    fn audio_filter_pads_only_what_would_come_out_early() {
        assert_eq!(
            audio_filter(":resampler=soxr:precision=28", -2257),
            "aresample=async=1:min_hard_comp=0.005,aresample=44100:resampler=soxr:precision=28,asetpts=N/SR/TB"
        );
        assert_eq!(
            audio_filter("", 918),
            "aresample=async=1:min_hard_comp=0.005,aresample=44100,asetpts=N/SR/TB,adelay=delays=918S:all=1"
        );
    }

    /// The frames of the ID3v2.3 tag of `path`, sorted; a cover as its
    /// pixel size, since the two JPEG encoders differ.
    fn frames(path: &Path) -> Vec<(String, Vec<u8>)> {
        let data = std::fs::read(path).unwrap();
        assert_eq!(&data[..5], b"ID3\x03\x00");
        let size = data[6..10]
            .iter()
            .fold(0, |n, &b| (n << 7) | usize::from(b));
        let (mut at, mut frames) = (10, Vec::new());
        while at + 10 <= 10 + size && data[at] != 0 {
            let id = String::from_utf8_lossy(&data[at..at + 4]).into_owned();
            let len = u32::from_be_bytes(data[at + 4..at + 8].try_into().unwrap()) as usize;
            let body = &data[at + 10..at + 10 + len];
            at += 10 + len;
            match id.as_str() {
                "TSSE" => {}
                "APIC" => {
                    let jpeg = body.windows(2).position(|w| w == [0xFF, 0xD8]).unwrap();
                    let image = image::load_from_memory(&body[jpeg..]).unwrap();
                    frames.push((id, format!("{}x{}", image.width(), image.height()).into()));
                }
                _ => frames.push((id, body.to_vec())),
            }
        }
        frames.sort();
        frames
    }

    /// Issue #416: the tag and cover are what ffmpeg wrote for the same
    /// source, for one file of every format with every kind of tag. Needs
    /// ffmpeg to make the sources and to compare with, and LAME.
    #[test]
    fn tags_and_cover_are_what_ffmpeg_wrote() {
        use std::process::Command;
        let dir = std::env::temp_dir().join(format!("baken-cdjsafe-tags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ffmpeg = |args: &[&str]| {
            Command::new("ffmpeg")
                .args(["-nostdin", "-v", "error", "-y"])
                .args(args)
                .current_dir(&dir)
                .status()
                .is_ok_and(|s| s.success())
        };
        if lame::lame_version().is_err()
            || !ffmpeg(&[
                "-f",
                "lavfi",
                "-i",
                "testsrc=s=1000x800:d=1",
                "-frames:v",
                "1",
                "big.jpg",
            ])
            || !ffmpeg(&[
                "-f",
                "lavfi",
                "-i",
                "testsrc=s=400x300:d=1",
                "-frames:v",
                "1",
                "small.png",
            ])
        {
            eprintln!("ffmpeg or LAME not available, skipping");
            return;
        }
        let tags = [
            "title=Tïtle ö",
            "artist=The Artist",
            "album=An Album",
            "album_artist=Album Artist",
            "genre=Techno",
            "track=3/12",
            "disc=1/2",
            "date=2024-05-17",
            "composer=Composer",
            "copyright=(c) Label",
            "publisher=The Label",
            "encoded_by=Somebody",
            "comment=A comment",
            "language=eng",
            "grouping=High",
            "lyrics=La la",
            "compilation=1",
            "TBPM=140",
            "BPM=140",
            "TKEY=8A",
            "INITIALKEY=8A",
            "ISRC=DEABC2400001",
            "label=Other Label",
            "MYTAG=custom value",
            "performer=Performer",
            "REPLAYGAIN_TRACK_GAIN=-6.5 dB",
        ];
        let sources: [(&str, Option<&str>, &[&str]); 8] = [
            ("a.flac", Some("big.jpg"), &["-c:a", "flac"]),
            ("b.m4a", Some("big.jpg"), &["-c:a", "alac"]),
            ("c.m4a", Some("small.png"), &["-c:a", "aac"]),
            (
                "d.mp3",
                Some("big.jpg"),
                &["-c:a", "libmp3lame", "-id3v2_version", "3"],
            ),
            (
                "e.mp3",
                None,
                &["-c:a", "libmp3lame", "-id3v2_version", "4"],
            ),
            ("f.aiff", None, &["-c:a", "pcm_s16be", "-write_id3v2", "1"]),
            ("g.wav", None, &["-c:a", "pcm_s16le"]),
            (
                "h.flac",
                None,
                &[
                    "-c:a",
                    "flac",
                    "-metadata",
                    "date=1999",
                    "-metadata",
                    "lyrics=",
                ],
            ),
        ];
        let mut checked = 0;
        for (name, picture, codec) in sources {
            let mut args = vec!["-f", "lavfi", "-i", "sine=f=440:r=44100:d=1", "-ac", "2"];
            if let Some(picture) = picture {
                args.extend(["-i", picture, "-map", "0:a", "-map", "1:v", "-c:v", "copy"]);
                args.extend(["-disposition:v", "attached_pic"]);
            }
            for tag in &tags {
                args.extend(["-metadata", tag]);
            }
            args.extend(codec);
            args.push(name);
            if !ffmpeg(&args) {
                eprintln!("ffmpeg cannot write {name}, skipping it");
                continue;
            }
            let src = dir.join(name);
            let info = probe(&src).unwrap();
            let (theirs, ours) = (dir.join("theirs.mp3"), dir.join("ours.mp3"));
            with_ffmpeg(&src, &theirs, 2257, 0, "test").unwrap();
            assert!(natively(&src, &ours, &info, 2257, 0).is_ok(), "{name}");
            let show = |f: &[(String, Vec<u8>)]| -> Vec<String> {
                f.iter()
                    .map(|(id, body)| format!("{id} {}", body.escape_ascii()))
                    .collect()
            };
            let (theirs, ours) = (frames(&theirs), frames(&ours));
            let (a, b) = (show(&ours), show(&theirs));
            let only = |x: &[String], y: &[String]| -> Vec<String> {
                x.iter().filter(|l| !y.contains(l)).cloned().collect()
            };
            assert_eq!(
                only(&a, &b),
                only(&b, &a),
                "{name}: only ours, only ffmpeg's"
            );
            assert_eq!(a.len(), b.len(), "{name}");
            assert_eq!(
                theirs.iter().any(|(id, _)| id == "APIC"),
                picture.is_some(),
                "{name}"
            );
            assert_eq!(shift_of(&dir.join("ours.mp3")), Some(2257.0 / 44100.0));
            checked += 1;
        }
        assert!(checked > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Frames that do not decode become silence, and what follows stays where
    /// it was, natively and through ffmpeg (issue #467).
    #[test]
    fn a_damaged_frame_does_not_move_the_rest() {
        let dir = std::env::temp_dir().join(format!("baken-damaged-mp3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let clean = dir.join("clean.mp3");
        let clicks = "aevalsrc=if(eq(mod(n\\,22050)\\,11025)\\,0.9\\,0):s=44100:d=4";
        let made = std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", clicks])
            .args([
                "-ac",
                "2",
                "-c:a",
                "libmp3lame",
                "-b:a",
                "320k",
                "-id3v2_version",
                "0",
            ])
            .arg(&clean)
            .status();
        if !made.is_ok_and(|s| s.success()) {
            eprintln!("ffmpeg not available, skipping");
            return;
        }
        // Between the clicks at 1.75 and 2.25 s, eight frames keep their
        // header and lose their side info.
        let mut bytes = std::fs::read(&clean).unwrap();
        let (mut at, mut frame) = (0, 0);
        while at + 36 <= bytes.len() {
            if (72..80).contains(&frame) {
                bytes[at + 4..at + 36].fill(0xFF);
            }
            at += 144 * 320_000 / 44100 + usize::from(bytes[at + 2] >> 1 & 1);
            frame += 1;
        }
        let damaged = dir.join("damaged.mp3");
        std::fs::write(&damaged, &bytes).unwrap();

        let clicks = |path: &Path| -> Vec<usize> {
            let mut mono = Vec::new();
            crate::decode::decode_with(File::open(path).unwrap(), Some("mp3"), |buf, _, ch| {
                mono.extend(buf.chunks(ch).map(|f| f[0].abs()));
            })
            .unwrap();
            let loud = (0..mono.len()).filter(|&i| mono[i] > 0.4);
            let mut found: Vec<usize> = Vec::new();
            for i in loud {
                if found.last().is_none_or(|&last| i - last > 1000) {
                    found.push(i);
                }
            }
            found
        };
        let info = probe(&clean).unwrap();
        let out = dir.join("out.mp3");
        assert_eq!(clicks(&clean).len(), 8);
        assert_eq!(clicks(&damaged), clicks(&clean), "decoded");
        if let Ok(errors) = natively(&clean, &out, &info, 0, 0) {
            assert_eq!(errors, None);
            let expected = clicks(&out);
            let errors = natively(&damaged, &out, &info, 0, 0).ok().flatten();
            let errors = errors.expect("damage not reported");
            assert!(errors.count >= 8, "{errors:?}");
            assert!((1.8..2.0).contains(&errors.first_at.unwrap()), "{errors:?}");
            assert_eq!(clicks(&out), expected, "natively");
        }
        assert_eq!(with_ffmpeg(&clean, &out, 0, 0, "test").unwrap(), None);
        let expected = clicks(&out);
        let errors = with_ffmpeg(&damaged, &out, 0, 0, "test").unwrap();
        assert!(errors.is_some_and(|e| e.count >= 8), "{errors:?}");
        assert_eq!(clicks(&out), expected, "through ffmpeg");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn counts_decode_errors_in_ffmpeg_log() {
        let log = "[aac @ 0x1] channel element 2.0 is not allocated\n\
            [aist#0:0/aac @ 0x2] [dec:aac @ 0x3] Error submitting packet to decoder: Invalid data found when processing input\n\
            size=  13052KiB time=00:05:34.00\n\
            [aist#0:0/aac @ 0x2] [dec:aac @ 0x3] Error submitting packet to decoder: Invalid data found when processing input\n";
        assert_eq!(decode_errors(log), 2);
        assert_eq!(decode_errors("size=  13052KiB time=00:05:34.00"), 0);
    }
}
