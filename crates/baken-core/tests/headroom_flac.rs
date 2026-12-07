//! FLAC gain without ffmpeg (issue #412), held to what ffmpeg's `volume`
//! filter and FLAC encoder made of the same files up to 4.17.0: samples
//! within 1 LSB, the same loudness and true peak, the MD5 in STREAMINFO
//! that of the new audio, and the tags without their ReplayGain names.
//! baken itself runs without ffmpeg; the test needs it on `PATH` to make
//! the sources and the reference, and returns early without it.

use baken_core::headroom::{self, GainMode, TpTargetMode};
use baken_core::CancelToken;
use std::path::{Path, PathBuf};
use std::process::Command;

fn ffmpeg(args: &[&str]) -> bool {
    Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y"])
        .args(args)
        .status()
        .is_ok_and(|s| s.success())
}

/// Eight seconds of two detuned sines with a little noise, at `bits` (16 or
/// 24), quiet enough that headroom raises it, with a title and ReplayGain
/// comments.
fn source(path: &Path, rate: u32, channels: u32, bits: u32) -> bool {
    let signal = format!(
        "aevalsrc=0.15*sin(2*PI*440*t)+0.1*sin(2*PI*447*t+1)+0.01*(random(0)-0.5):s={rate}:d=8"
    );
    let fmt = if bits == 16 { "s16" } else { "s32" };
    let channels = channels.to_string();
    let bits = bits.to_string();
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &signal,
        "-ac",
        &channels,
        "-c:a",
        "flac",
        "-sample_fmt",
        fmt,
        "-bits_per_raw_sample",
        &bits,
        "-metadata",
        "title=Bake'n Deck",
        "-metadata",
        "REPLAYGAIN_TRACK_GAIN=-3.00 dB",
        "-metadata",
        "replaygain_track_peak=0.5",
        path.to_str().unwrap(),
    ])
}

/// The decoded audio as little-endian signed integers of the stream's depth.
fn pcm(path: &Path, bits: u32) -> Vec<i64> {
    let format = if bits == 16 { "s16le" } else { "s24le" };
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-f", format, "-"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let width = bits as usize / 8;
    out.stdout
        .chunks_exact(width)
        .map(|b| {
            let mut v = [0u8; 8];
            v[..width].copy_from_slice(b);
            i64::from_le_bytes(v) << (64 - bits) >> (64 - bits)
        })
        .collect()
}

/// The MD5 of the decoded audio, as STREAMINFO should carry it.
fn audio_md5(path: &Path, bits: u32) -> String {
    let codec = if bits == 16 { "pcm_s16le" } else { "pcm_s24le" };
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-c:a", codec, "-f", "hash", "-hash", "md5", "-"])
        .output()
        .unwrap();
    String::from_utf8(out.stdout)
        .unwrap()
        .trim()
        .trim_start_matches("MD5=")
        .to_string()
}

fn streaminfo_md5(file: &[u8]) -> String {
    let at = file.windows(4).position(|w| w == b"fLaC").unwrap() + 8 + 18;
    file[at..at + 16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn analyze(files: &[PathBuf]) -> Vec<headroom::AudioAnalysis> {
    let out = headroom::analyze(
        files,
        TpTargetMode::Uniform(-0.5),
        GainMode::Normalize,
        &(),
        &CancelToken::new(),
    )
    .unwrap();
    assert!(out.failures.is_empty(), "{:?}", out.failures);
    out.analyses
}

#[test]
fn flac_gain_matches_what_ffmpeg_made() {
    if !ffmpeg(&["-version"]) {
        return;
    }
    let dir = std::env::temp_dir().join(format!("baken-headroom-flac-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cases = [
        (44100, 2, 16),
        (48000, 2, 24),
        (96000, 1, 24),
        (44100, 1, 16),
    ];
    let mut files = Vec::new();
    for (rate, channels, bits) in cases {
        let path = dir.join(format!("{rate}-{channels}ch-{bits}bit.flac"));
        assert!(source(&path, rate, channels, bits), "{path:?}");
        files.push(path);
    }

    let analyses = analyze(&files);
    // The reference: what 4.17.0 ran for the same gain.
    let mut references = Vec::new();
    for ((a, path), (_, _, bits)) in analyses.iter().zip(&files).zip(cases) {
        assert!(a.needs_gain(), "{path:?}");
        let reference = path.with_extension("ffmpeg.flac");
        let fmt = if bits == 16 { "s16" } else { "s32" };
        let volume = format!("volume={}dB", a.effective_gain);
        assert!(ffmpeg(&[
            "-i",
            path.to_str().unwrap(),
            "-af",
            &volume,
            "-c:a",
            "flac",
            "-sample_fmt",
            fmt,
            reference.to_str().unwrap(),
        ]));
        references.push(reference);
    }

    // From here on baken has no ffmpeg (the test's own calls do not go
    // through it), so the gain cannot take the old route.
    baken_core::set_tools(baken_core::Tools {
        ffmpeg: dir.join("no-ffmpeg"),
        ffprobe: dir.join("no-ffprobe"),
    });
    let applied = headroom::apply(&analyses, &dir, None, &(), &CancelToken::new());
    assert!(applied.failures.is_empty(), "{:?}", applied.failures);

    let after = analyze(&files);
    let reference = analyze(&references);
    for (((path, ours), theirs), (_, _, bits)) in
        files.iter().zip(&after).zip(&reference).zip(cases)
    {
        let (x, y) = (pcm(path, bits), pcm(&theirs.path, bits));
        assert_eq!(x.len(), y.len(), "{path:?}");
        let worst = x.iter().zip(&y).map(|(a, b)| (a - b).abs()).max().unwrap();
        assert!(worst <= 1, "{path:?}: {worst} LSB");
        assert!((ours.input_i - theirs.input_i).abs() < 0.05, "{path:?}");
        assert!((ours.input_tp - theirs.input_tp).abs() < 0.05, "{path:?}");

        let file = std::fs::read(path).unwrap();
        assert_eq!(streaminfo_md5(&file), audio_md5(path, bits), "{path:?}");
        assert!(file.windows(11).any(|w| w == b"Bake'n Deck"), "{path:?}");
        let upper = String::from_utf8_lossy(&file).to_ascii_uppercase();
        assert!(!upper.contains("REPLAYGAIN_"), "{path:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
