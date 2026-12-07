//! Microsoft and IMA ADPCM WAV are measured without ffmpeg (issue #417):
//! symphonia's `adpcm` decoder gives the loudness and true peak of the same
//! audio decoded by ffmpeg into 16-bit PCM. The test needs ffmpeg on `PATH`
//! to make the files and returns early without it.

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

fn convert(from: &Path, codec: &str, to: &Path) -> bool {
    ffmpeg(&[
        "-i",
        from.to_str().unwrap(),
        "-c:a",
        codec,
        to.to_str().unwrap(),
    ])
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
fn adpcm_wav_is_measured_without_ffmpeg() {
    if !ffmpeg(&["-version"]) {
        return;
    }
    let dir = std::env::temp_dir().join(format!("baken-headroom-adpcm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("source.wav");
    assert!(ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "aevalsrc=0.3*sin(2*PI*440*t)+0.1*sin(2*PI*3000*t)|0.2*sin(2*PI*660*t):s=44100:d=6",
        "-c:a",
        "pcm_s16le",
        source.to_str().unwrap(),
    ]));

    let mut adpcm = Vec::new();
    let mut decoded = Vec::new();
    for codec in ["adpcm_ms", "adpcm_ima_wav"] {
        let file = dir.join(format!("{codec}.wav"));
        let pcm = dir.join(format!("{codec}-pcm.wav"));
        assert!(convert(&source, codec, &file), "{codec}");
        assert!(convert(&file, "pcm_s16le", &pcm), "{codec}");
        adpcm.push(file);
        decoded.push(pcm);
    }

    baken_core::set_tools(baken_core::Tools {
        ffmpeg: dir.join("no-ffmpeg"),
        ffprobe: dir.join("no-ffprobe"),
    });
    for (ours, theirs) in analyze(&adpcm).iter().zip(analyze(&decoded)) {
        assert!(
            (ours.input_i - theirs.input_i).abs() < 0.05,
            "{:?}: {} against {}",
            ours.path,
            ours.input_i,
            theirs.input_i
        );
        assert!(
            (ours.input_tp - theirs.input_tp).abs() < 0.05,
            "{:?}: {} against {}",
            ours.path,
            ours.input_tp,
            theirs.input_tp
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
