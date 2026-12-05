//! `cdjsafe::probe` reads a file from its own headers (issue #414) and must
//! say what ffprobe said, field by field, for every format the player matrix
//! and the converter look at. Files are made by ffmpeg; Apple's HE-AAC encoder
//! (`aac_at`) is used when the ffmpeg build has it. Needs ffmpeg and ffprobe
//! on `PATH`; returns early without them.

use baken_core::cdjsafe::{probe, SourceInfo};
use std::path::{Path, PathBuf};
use std::process::Command;

fn ffmpeg(out: &Path, rate: u32, channels: u32, args: &[&str]) -> bool {
    Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg(format!("sine=frequency=440:duration=3:sample_rate={rate}"))
        .args(["-ac", &channels.to_string()])
        .args(args)
        .arg(out)
        .status()
        .is_ok_and(|s| s.success())
}

/// What the ffprobe reading of 4.17.0 made of `path`.
fn ffprobe(path: &Path) -> SourceInfo {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .args(["-select_streams", "a:0"])
        .arg(path)
        .output()
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let stream = &json["streams"][0];
    let format = &json["format"];
    let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
    let number = |v: &serde_json::Value| -> Option<u32> {
        match v {
            serde_json::Value::Number(n) => n.as_u64().map(|n| n as u32),
            serde_json::Value::String(s) => s.parse().ok(),
            _ => None,
        }
        .filter(|&n| n > 0)
    };
    let codec = text(&stream["codec_name"]);
    let tag = text(&stream["codec_tag_string"]);
    SourceInfo {
        container: text(&format["format_name"]),
        profile: (codec == "aac").then(|| text(&stream["profile"])),
        codec,
        // The fourcc for MP4 and AIFF-C, which is all baken reads of it.
        codec_tag: if tag.starts_with('[') {
            String::new()
        } else {
            tag
        },
        sample_rate: number(&stream["sample_rate"]).unwrap_or(0),
        bitrate_kbps: number(&stream["bit_rate"])
            .or_else(|| number(&format["bit_rate"]))
            .map(|bps| (bps + 500) / 1000),
        bit_depth: number(&stream["bits_per_raw_sample"])
            .or_else(|| number(&stream["bits_per_sample"])),
        channels: number(&stream["channels"]).unwrap_or(0),
    }
}

#[test]
fn probe_says_what_ffprobe_said() {
    if Command::new("ffprobe").arg("-version").output().is_err() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("baken-probe-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let cases: &[(&str, u32, u32, &[&str])] = &[
        ("s16.wav", 44100, 2, &["-c:a", "pcm_s16le"]),
        ("s24-96k.wav", 96000, 2, &["-c:a", "pcm_s24le"]),
        ("s32.wav", 48000, 2, &["-c:a", "pcm_s32le"]),
        ("f32.wav", 44100, 2, &["-c:a", "pcm_f32le"]),
        ("u8-mono.wav", 22050, 1, &["-c:a", "pcm_u8"]),
        ("six.wav", 48000, 6, &["-c:a", "pcm_s24le"]),
        ("s16.aiff", 44100, 2, &["-c:a", "pcm_s16be"]),
        ("s24.aiff", 48000, 2, &["-c:a", "pcm_s24be"]),
        ("s8.aiff", 44100, 1, &["-c:a", "pcm_s8"]),
        ("16.flac", 44100, 2, &["-c:a", "flac"]),
        ("24.flac", 96000, 2, &["-c:a", "flac", "-sample_fmt", "s32"]),
        (
            "cbr320.mp3",
            44100,
            2,
            &["-c:a", "libmp3lame", "-b:a", "320k"],
        ),
        ("vbr.mp3", 44100, 2, &["-c:a", "libmp3lame", "-q:a", "0"]),
        (
            "cbr-no-header.mp3",
            48000,
            2,
            &["-c:a", "libmp3lame", "-b:a", "128k", "-write_xing", "0"],
        ),
        (
            "mpeg2.mp3",
            22050,
            1,
            &["-c:a", "libmp3lame", "-b:a", "64k"],
        ),
        (
            "mpeg25.mp3",
            8000,
            2,
            &["-c:a", "libmp3lame", "-b:a", "16k"],
        ),
        ("layer2.mp3", 44100, 2, &["-c:a", "mp2", "-f", "mp2"]),
        ("lc.m4a", 44100, 2, &["-c:a", "aac", "-b:a", "256k"]),
        ("lc-48k-mono.mp4", 48000, 1, &["-c:a", "aac", "-b:a", "96k"]),
        ("alac16.m4a", 44100, 2, &["-c:a", "alac"]),
        (
            "alac24.m4a",
            96000,
            2,
            &["-c:a", "alac", "-sample_fmt", "s32p"],
        ),
        (
            "he.m4a",
            44100,
            2,
            &["-c:a", "aac_at", "-profile:a", "4", "-b:a", "64k"],
        ),
        (
            "he-v2.m4a",
            44100,
            2,
            &["-c:a", "aac_at", "-profile:a", "28", "-b:a", "32k"],
        ),
        (
            "he.aac",
            44100,
            2,
            &["-c:a", "aac_at", "-profile:a", "4", "-b:a", "64k"],
        ),
        ("vorbis.ogg", 44100, 2, &["-c:a", "libvorbis"]),
        ("opus.ogg", 48000, 2, &["-c:a", "libopus"]),
    ];
    let mut checked = Vec::new();
    for &(name, rate, channels, args) in cases {
        let path: PathBuf = dir.join(name);
        // Encoders this ffmpeg build lacks (aac_at off macOS, libvorbis)
        // are skipped; the others must all be there.
        if !ffmpeg(&path, rate, channels, args) {
            assert!(
                args.iter()
                    .any(|a| matches!(*a, "aac_at" | "libvorbis" | "libopus")),
                "ffmpeg could not write {name}"
            );
            continue;
        }
        assert_eq!(probe(&path).unwrap(), ffprobe(&path), "{name}");
        checked.push(name);
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(checked.len() >= 21, "only {checked:?}");
}

/// Where ffprobe only estimated, the average over every frame is taken.
#[test]
fn raw_adts_bitrate_is_the_average_over_its_frames() {
    let dir = std::env::temp_dir().join(format!("baken-probe-adts-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("lc.aac");
    if !ffmpeg(&path, 44100, 2, &["-c:a", "aac", "-b:a", "256k"]) {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    let info = probe(&path).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        (info.container.as_str(), info.codec.as_str()),
        ("aac", "aac")
    );
    assert_eq!(info.profile.as_deref(), Some("LC"));
    // ffmpeg's encoder lands a little under its target; ffprobe guessed
    // about 200 kbps for the same stream.
    let kbps = info.bitrate_kbps.unwrap();
    assert!((230..=262).contains(&kbps), "{kbps} kbps");
}
