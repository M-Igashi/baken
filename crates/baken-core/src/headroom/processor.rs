use anyhow::{anyhow, bail, Context, Result};
use std::fs::{self, OpenOptions};
use std::path::{Component, Path, PathBuf};

use super::analyzer::{AudioAnalysis, GainMethod};
use super::replaygain;
use super::tags::{self, Tags};
use super::{alac, flac, pcm};

/// Whether the gain of `analysis` is written by ffmpeg: compressed WAV, and
/// Apple Lossless in a file with more than one track or more than two
/// channels, which baken does not rewrite itself.
pub fn gains_with_ffmpeg(analysis: &AudioAnalysis) -> bool {
    analysis.gain_method == GainMethod::FfmpegLossless
        && !pcm::handles(&analysis.path)
        && !flac::handles(&analysis.path)
        && !alac::handles(&analysis.path)
}

/// Whether applying gain to this file could actually write it.
///
/// The lossless path finishes with `rename`, which only needs write
/// permission on the *directory*, so it would replace a read-only file and
/// leave the replacement carrying the temp file's mode: the protection the
/// user set disappears, while the same library on Windows refuses the write
/// outright (issue #131). Opening the target the way the native MP3 and AAC
/// path already does is the check that matches what the apply will really
/// ask for, and unlike `access(W_OK)` it is not fooled by the synthesised
/// permissions on volumes mounted `noowners` (baken-mac#32). Nothing is
/// truncated: the handle is opened for writing and dropped.
pub fn is_writable(path: &Path) -> bool {
    OpenOptions::new().write(true).open(path).is_ok()
}

fn ensure_writable(path: &Path) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .open(path)
        .map(|_| ())
        .context("file is read-only or locked; it cannot be rewritten")
}

pub fn create_backup_dir(base_dir: &Path) -> Result<PathBuf> {
    ensure_backup_dir(&base_dir.join("backup"))
}

/// Create (if needed) and mark a backup directory. The marker file lets the
/// scanner skip backup copies on subsequent runs (issue #45) without relying
/// on magic directory names.
pub fn ensure_backup_dir(backup_dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(backup_dir).context("Failed to create backup directory")?;
    let marker = backup_dir.join(super::scanner::BACKUP_MARKER);
    // Fixed content, so an unconditional write is idempotent — no exists() check.
    fs::write(
        &marker,
        "Created by baken; this directory is skipped when scanning.\n",
    )
    .context("Failed to write backup marker file")?;
    Ok(backup_dir.to_path_buf())
}

fn backup_file(file_path: &Path, base_dir: &Path, backup_dir: &Path) -> Result<PathBuf> {
    let backup_path = crate::fsname::native(&backup_dir.join(backup_relative(file_path, base_dir)));

    if let Some(parent) = backup_path.parent() {
        fs::create_dir_all(parent).context("Failed to create backup subdirectory")?;
    }

    let backup_path = reserve(&backup_path).context("Failed to backup file")?;
    if let Err(e) = fs::copy(file_path, &backup_path) {
        let _ = fs::remove_file(&backup_path);
        return Err(e).context("Failed to backup file");
    }

    Ok(backup_path)
}

/// Where a file goes inside the backup directory: its path under `base_dir`,
/// so files of one name in different folders don't collide. `base_dir` can be
/// empty (inputs without a common parent), making `strip_prefix` return the
/// path unchanged. An absolute path would hijack `join` and copy the file
/// onto itself, and one with `..` would land outside the backup directory
/// (issue #318), so those fall back to the bare filename.
fn backup_relative(file_path: &Path, base_dir: &Path) -> PathBuf {
    let inside = |p: &&Path| {
        p.components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
    };
    file_path
        .strip_prefix(base_dir)
        .ok()
        .filter(inside)
        .map(|p| {
            p.components()
                .filter(|c| matches!(c, Component::Normal(_)))
                .collect::<PathBuf>()
        })
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| file_path.file_name().unwrap_or_default().into())
}

/// Create an empty file at `path`, or at `<stem> (2).<ext>`, `(3)`, … when
/// that name is taken, and return the name. A backup never replaces a file
/// already in the backup directory: after a second run that file is the
/// original, and the one being backed up is already processed (issue #318).
fn reserve(path: &Path) -> std::io::Result<PathBuf> {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let mut candidate = path.to_path_buf();
    let mut n = 1;
    loop {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                n += 1;
                candidate = path.with_file_name(format!("{stem} ({n}){ext}"));
            }
            Err(e) => return Err(e),
        }
    }
}

/// PCM codecs each container's muxer accepts. A source codec outside its
/// container's list (a compressed payload in a WAV/AIFF wrapper) falls back to
/// the 24-bit default, which is what every file got before issue #74.
const AIFF_PCM: &[&str] = &[
    "pcm_s8",
    "pcm_u8",
    "pcm_s16le",
    "pcm_s16be",
    "pcm_s24be",
    "pcm_s32be",
    "pcm_f32be",
    "pcm_f64be",
];
const WAV_PCM: &[&str] = &[
    "pcm_u8",
    "pcm_s16le",
    "pcm_s24le",
    "pcm_s32le",
    "pcm_f32le",
    "pcm_f64le",
];

/// Source sample format, used to write a gain-adjusted lossless file back at
/// its original bit depth instead of promoting everything to 24-bit (issue #74).
#[derive(Debug, Clone)]
struct SourceFormat {
    codec: String,
    /// Meaningful bit depth, or None when the file states none.
    bits: Option<u32>,
}

fn probe_source_format(path: &Path) -> Option<SourceFormat> {
    let info = crate::cdjsafe::probe(path).ok()?;
    (!info.codec.is_empty()).then_some(SourceFormat {
        codec: info.codec,
        bits: info.bit_depth,
    })
}

/// ffmpeg output arguments for a lossless container, preserving the source's
/// bit depth where the muxer allows it.
///
/// `extension` must already be lowercased. `source` is None when the file could
/// not be read, in which case the pre-#74 defaults apply.
fn output_args(extension: &str, source: Option<&SourceFormat>) -> Vec<String> {
    let pcm_codec = |allowed: &[&str], fallback: &str| {
        source
            .map(|s| s.codec.as_str())
            .filter(|codec| allowed.contains(codec))
            .unwrap_or(fallback)
            .to_string()
    };

    match extension {
        // The volume filter emits float, so without an explicit -sample_fmt
        // ffmpeg negotiates s32 and writes 24-bit even for a 16-bit source.
        // Its FLAC encoder only accepts s16/s32, so 17..24-bit all map to s32.
        "flac" => {
            let sample_fmt = match source.and_then(|s| s.bits) {
                Some(bits) if bits <= 16 => "s16",
                _ => "s32",
            };
            vec![
                "-c:a".into(),
                "flac".into(),
                "-sample_fmt".into(),
                sample_fmt.into(),
            ]
        }
        // ffmpeg's AIFF muxer drops ID3v2 chunks unless -write_id3v2 is set.
        "aiff" | "aif" => vec![
            "-c:a".into(),
            pcm_codec(AIFF_PCM, "pcm_s24be"),
            "-write_id3v2".into(),
            "1".into(),
        ],
        // Apple Lossless in an MP4 container. ffmpeg's alac encoder takes
        // s16p or s32p; s32p is written as 24-bit.
        "m4a" | "mp4" => {
            let sample_fmt = match source.and_then(|s| s.bits) {
                Some(bits) if bits <= 16 => "s16p",
                _ => "s32p",
            };
            vec![
                "-c:a".into(),
                "alac".into(),
                "-sample_fmt".into(),
                sample_fmt.into(),
            ]
        }
        // No -write_bext: its chunk comes back with the description,
        // originator and dates blank, so `tags` puts the source's back instead
        // (issue #218).
        "wav" => vec!["-c:a".into(), pcm_codec(WAV_PCM, "pcm_s24le")],
        _ => Vec::new(),
    }
}

/// Apply gain to lossless files using ffmpeg volume filter
fn apply_gain_ffmpeg(file_path: &Path, gain_db: f64) -> Result<()> {
    let extension = file_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("wav");
    let ext = extension.to_ascii_lowercase();
    let temp_path = crate::fsname::native(&file_path.with_extension(format!("tmp.{}", extension)));

    let volume_arg = format!("volume={}dB", gain_db);
    // ffmpeg re-emits only the metadata it understands, so the source's raw
    // tags go back over the output or GEOB/PRIV and the MP4 free-form atoms
    // are lost (issue #117). A WAV's plain `fmt ` and its `bext` go back the
    // same way, or the file comes back as WAVE_FORMAT_EXTENSIBLE and its BWF
    // description, originator and dates blank (issue #218).
    // Without their ReplayGain values, which describe the audio before the
    // gain; ffmpeg is told to drop its own copies below (issue #327).
    let tags = tags::read(file_path).and_then(Tags::without_replaygain);
    let source = probe_source_format(file_path);
    // The lossless path only handles .m4a/.mp4 when the payload is ALAC;
    // anything else in that container would be silently re-encoded as AAC.
    if matches!(ext.as_str(), "m4a" | "mp4")
        && source.as_ref().map(|s| s.codec.as_str()) != Some("alac")
    {
        bail!(
            "{} is not Apple Lossless (codec {}); lossless gain applies to ALAC only",
            file_path.display(),
            source.map(|s| s.codec).unwrap_or_else(|| "unknown".into())
        );
    }

    let mut cmd = crate::tools::ffmpeg();
    cmd.args(["-y", "-i"])
        .arg(file_path)
        .args(["-af", &volume_arg])
        // Stream-copy embedded artwork. Without this, muxer defaults re-encode
        // a JPEG cover to PNG and inflate the file (issue #77).
        .args(["-c:v", "copy"])
        .args(replaygain::ffmpeg_args())
        .args(output_args(&ext, source.as_ref()))
        .arg(&temp_path);

    let output = cmd
        .output()
        .context("Failed to run ffmpeg, which writes the gain of this file")?;

    if !output.status.success() {
        let _ = fs::remove_file(&temp_path);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("ffmpeg failed: {}", stderr));
    }

    restore_tags(&temp_path, tags.as_ref())?;
    // The new file takes the place of the old one, so it takes its mode too:
    // a private file stays private (issue #328).
    let finish = || -> Result<()> {
        fs::set_permissions(&temp_path, fs::metadata(file_path)?.permissions())?;
        crate::fsname::replace(&temp_path, file_path)?;
        Ok(())
    };
    finish()
        .inspect_err(|_| {
            let _ = fs::remove_file(&temp_path);
        })
        .context("Failed to rename processed file")
}

/// Put `tags` back over a freshly converted file, discarding it on failure so
/// a half-tagged result never replaces the original.
fn restore_tags(temp_path: &Path, tags: Option<&Tags>) -> Result<()> {
    let Some(tags) = tags else {
        return Ok(());
    };
    tags::restore(temp_path, tags).inspect_err(|_| {
        let _ = fs::remove_file(temp_path);
    })
}

/// Parse every AAC frame before anything is copied or written. mp3rgain
/// refuses HE-AAC itself, but only after the backup, and an analysis cached
/// by an older version may still ask for it (issue #268). A frame mp3rgain
/// cannot parse keeps its old level while the rest moves, which plays as a
/// click (mp3rgain#402), so such a file is left alone too.
fn ensure_aac_gainable(path: &Path) -> Result<()> {
    let frames = if mp3rgain::adts::is_adts_file(path) {
        mp3rgain::adts::analyze_adts_gains(path)
    } else {
        mp3rgain::aac::analyze_aac_gains(path)
    }
    .context("mp3rgain could not read the AAC frames")?;
    if frames.has_sbr() {
        return Err(crate::Error::HeAac.into());
    }
    match frames.parse_warnings() {
        0 => Ok(()),
        n => bail!(
            "{n} AAC frames could not be parsed; a gain change would leave them at their old level, heard as clicks, so the file is left as it is"
        ),
    }
}

pub fn process_file(
    analysis: &AudioAnalysis,
    base_dir: &Path,
    backup_dir: Option<&Path>,
) -> Result<()> {
    if !analysis.needs_gain() {
        return Ok(());
    }

    let file_path = analysis.path.as_path();

    // Before the backup, not after: a file we cannot write is a file we have
    // no reason to copy (issue #134), and the lossless path would otherwise
    // replace it regardless of its permissions (issue #131).
    ensure_writable(file_path)?;
    if analysis.gain_method == GainMethod::AacLossless {
        ensure_aac_gainable(file_path)?;
    }

    if let Some(backup) = backup_dir {
        backup_file(file_path, base_dir, backup).context("Backup failed")?;
    }

    // Native MP3/AAC gain via mp3rgain, in 1.5 dB steps.
    let steps = analysis.lossless_gain_steps;
    // The ReplayGain tags of a file whose level moved go with it (issue
    // #327); the lossless path drops them while it rewrites the file.
    match analysis.gain_method {
        // Uncompressed WAV and AIFF are scaled where they lie (issue #411),
        // FLAC and Apple Lossless are decoded and encoded again in-process
        // (issues #412 and #413); what is left goes through ffmpeg.
        GainMethod::FfmpegLossless if pcm::handles(file_path) => {
            pcm::apply_gain(file_path, analysis.effective_gain)
        }
        GainMethod::FfmpegLossless if flac::handles(file_path) => {
            flac::apply_gain(file_path, analysis.effective_gain)
        }
        GainMethod::FfmpegLossless if alac::handles(file_path) => {
            alac::apply_gain(file_path, analysis.effective_gain)
        }
        GainMethod::FfmpegLossless => apply_gain_ffmpeg(file_path, analysis.effective_gain),
        GainMethod::Mp3Lossless if steps != 0 => {
            mp3rgain::apply_gain(file_path, steps).context("mp3rgain failed to apply MP3 gain")?;
            replaygain::strip_leading_id3v2(file_path)?;
            replaygain::strip_ape(file_path)
        }
        // Raw ADTS has no `moov`, so the MP4 path refused every `.aac` file.
        GainMethod::AacLossless if steps != 0 => {
            if mp3rgain::adts::is_adts_file(file_path) {
                mp3rgain::adts::apply_adts_gain(file_path, file_path, steps, None)
                    .context("mp3rgain failed to apply AAC gain")?;
                replaygain::strip_leading_id3v2(file_path)
            } else {
                mp3rgain::aac::apply_aac_gain_to_path(file_path, file_path, steps)
                    .context("mp3rgain failed to apply AAC gain")?;
                replaygain::strip_mp4(file_path)
            }
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(codec: &str, bits: Option<u32>) -> SourceFormat {
        SourceFormat {
            codec: codec.to_string(),
            bits,
        }
    }

    fn codec_of(args: &[String]) -> &str {
        &args[args.iter().position(|a| a == "-c:a").unwrap() + 1]
    }

    fn value_of(args: &[String], flag: &str) -> Option<String> {
        args.iter()
            .position(|a| a == flag)
            .map(|i| args[i + 1].clone())
    }

    /// Issue #74: a 16-bit source must not come back as 24-bit.
    #[test]
    fn preserves_source_bit_depth() {
        let aiff = output_args("aiff", Some(&source("pcm_s16be", Some(16))));
        assert_eq!(codec_of(&aiff), "pcm_s16be");

        let wav = output_args("wav", Some(&source("pcm_s16le", Some(16))));
        assert_eq!(codec_of(&wav), "pcm_s16le");

        let flac = output_args("flac", Some(&source("flac", Some(16))));
        assert_eq!(value_of(&flac, "-sample_fmt").as_deref(), Some("s16"));
    }

    /// 32-bit float masters were silently truncated to 24-bit integer.
    #[test]
    fn preserves_float_sources() {
        let aiff = output_args("aiff", Some(&source("pcm_f32be", Some(32))));
        assert_eq!(codec_of(&aiff), "pcm_f32be");

        let wav = output_args("wav", Some(&source("pcm_f32le", Some(32))));
        assert_eq!(codec_of(&wav), "pcm_f32le");
    }

    #[test]
    fn keeps_24_bit_sources_at_24_bit() {
        assert_eq!(
            codec_of(&output_args("aiff", Some(&source("pcm_s24be", Some(24))))),
            "pcm_s24be"
        );
        let flac = output_args("flac", Some(&source("flac", Some(24))));
        assert_eq!(value_of(&flac, "-sample_fmt").as_deref(), Some("s32"));
    }

    /// A codec the container's muxer can't write, and an unreadable probe, both
    /// fall back to the pre-#74 24-bit output rather than failing the run.
    #[test]
    fn alac_keeps_its_container_and_bit_depth() {
        let m4a16 = output_args("m4a", Some(&source("alac", Some(16))));
        assert_eq!(codec_of(&m4a16), "alac");
        assert!(m4a16.contains(&"s16p".to_string()));
        let m4a24 = output_args("m4a", Some(&source("alac", Some(24))));
        assert!(m4a24.contains(&"s32p".to_string()));
        assert_eq!(codec_of(&output_args("mp4", None)), "alac");
    }

    #[test]
    fn falls_back_when_codec_not_writable() {
        // Byte order is container-specific: LE flavours can't go into AIFF.
        assert_eq!(
            codec_of(&output_args("aiff", Some(&source("pcm_s24le", Some(24))))),
            "pcm_s24be"
        );
        assert_eq!(
            codec_of(&output_args("wav", Some(&source("pcm_s16be", Some(16))))),
            "pcm_s24le"
        );
        assert_eq!(codec_of(&output_args("aiff", None)), "pcm_s24be");
        assert_eq!(codec_of(&output_args("wav", None)), "pcm_s24le");
        let flac = output_args("flac", None);
        assert_eq!(value_of(&flac, "-sample_fmt").as_deref(), Some("s32"));
    }

    #[test]
    fn metadata_flags_are_kept() {
        let aiff = output_args("aif", Some(&source("pcm_s16be", Some(16))));
        assert_eq!(value_of(&aiff, "-write_id3v2").as_deref(), Some("1"));
        let wav = output_args("wav", Some(&source("pcm_s16le", Some(16))));
        assert_eq!(value_of(&wav, "-write_bext"), None);
        assert!(output_args("ogg", None).is_empty());
    }

    /// Issue #131: `rename` only needs the directory, so without this guard
    /// the lossless path replaced a read-only file and the replacement came
    /// out writable.
    #[test]
    #[cfg(unix)]
    fn a_read_only_file_is_not_writable() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("baken-writable-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("track.wav");
        fs::write(&path, b"").unwrap();
        assert!(is_writable(&path));

        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        assert!(!is_writable(&path));
        assert!(ensure_writable(&path).is_err());

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    /// The probe must not truncate: it is run over the user's library before
    /// anything has been decided.
    #[test]
    fn checking_writability_leaves_the_file_alone() {
        let dir = std::env::temp_dir().join(format!("baken-writable-keep-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("track.wav");
        fs::write(&path, b"not empty").unwrap();

        assert!(is_writable(&path));
        assert_eq!(fs::read(&path).unwrap(), b"not empty");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_file_is_not_writable() {
        let path = std::env::temp_dir().join(format!("baken-absent-{}.wav", std::process::id()));
        let _ = fs::remove_file(&path);
        assert!(!is_writable(&path));
    }

    fn backup_scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("baken-backup-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("backup")).unwrap();
        dir
    }

    /// Issue #318: the second run's backup is the already processed file.
    #[test]
    fn a_backup_never_replaces_one_already_there() {
        let dir = backup_scratch("twice");
        let track = dir.join("track.wav");
        let backup = dir.join("backup");

        fs::write(&track, b"original").unwrap();
        let first = backup_file(&track, &dir, &backup).unwrap();
        fs::write(&track, b"processed").unwrap();
        let second = backup_file(&track, &dir, &backup).unwrap();

        assert_eq!(first, backup.join("track.wav"));
        assert_eq!(second, backup.join("track (2).wav"));
        assert_eq!(fs::read(&first).unwrap(), b"original");
        assert_eq!(fs::read(&second).unwrap(), b"processed");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Issue #318: `.` and `../SetB` have no common parent.
    #[test]
    fn a_backup_path_stays_inside_the_backup_directory() {
        let relative = |file: &str, base: &str| backup_relative(Path::new(file), Path::new(base));
        assert_eq!(relative("/m/a/x.wav", "/m"), Path::new("a/x.wav"));
        assert_eq!(relative("../SetB/x.wav", ""), Path::new("x.wav"));
        assert_eq!(relative("a/../../x.wav", ""), Path::new("x.wav"));
        assert_eq!(relative("/abs/x.wav", ""), Path::new("x.wav"));
        assert_eq!(relative("./a/x.wav", ""), Path::new("a/x.wav"));
        assert_eq!(relative("x.wav", ""), Path::new("x.wav"));
    }
}
