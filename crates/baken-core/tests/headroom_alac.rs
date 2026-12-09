//! Apple Lossless gain without ffmpeg (issue #413), held to what ffmpeg's
//! `volume` filter and ALAC encoder made of the same files up to 4.18.0:
//! samples within 1 LSB and the same loudness and true peak. The new
//! samples are also exactly the old ones times the gain, ffmpeg and (on a
//! Mac) Apple's own decoder read the new packets, and the title stays.
//! baken itself runs without ffmpeg; the test needs it on `PATH` to make
//! the sources and the reference, and returns early without it.

use baken_core::headroom::{self, GainMode, TpTargetMode};
use baken_core::CancelToken;
use std::path::{Path, PathBuf};
use std::process::Command;

fn run(tool: &str, args: &[&str]) -> bool {
    Command::new(tool)
        .args(args)
        .output()
        .is_ok_and(|o| o.status.success())
}

fn ffmpeg(args: &[&str]) -> bool {
    run(
        "ffmpeg",
        &[&["-nostdin", "-v", "error", "-y"], args].concat(),
    )
}

/// Twelve seconds of detuned sines with a little noise, different on each
/// channel, quiet enough that headroom raises it.
fn signal(rate: u32) -> String {
    format!(
        "aevalsrc=0.15*sin(2*PI*440*t)+0.1*sin(2*PI*447*t+1)+0.01*(random(0)-0.5)|\
         0.12*sin(2*PI*220*t)+0.08*sin(2*PI*1001*t)+0.01*(random(1)-0.5):s={rate}:d=12"
    )
}

/// ALAC as ffmpeg writes it: `moov` after `mdat`.
fn ffmpeg_source(path: &Path, rate: u32, channels: u32, bits: u32) -> bool {
    let fmt = if bits == 16 { "s16p" } else { "s32p" };
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &signal(rate),
        "-ac",
        &channels.to_string(),
        "-c:a",
        "alac",
        "-sample_fmt",
        fmt,
        "-metadata",
        "title=Bake'n Deck",
        path.to_str().unwrap(),
    ])
}

/// ALAC as Apple's encoder writes it: `moov` first, and 32 bits when asked.
fn apple_source(path: &Path, rate: u32, channels: u32, bits: u32) -> bool {
    let wav = path.with_extension("wav");
    let codec = format!("pcm_s{bits}le");
    let made = ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &signal(rate),
        "-ac",
        &channels.to_string(),
        "-c:a",
        &codec,
        "-metadata",
        "title=Bake'n Deck",
        wav.to_str().unwrap(),
    ]) && run(
        "afconvert",
        &[
            "-f",
            "m4af",
            "-d",
            "alac",
            wav.to_str().unwrap(),
            path.to_str().unwrap(),
        ],
    );
    let _ = std::fs::remove_file(wav);
    made
}

/// The audio as ffmpeg decodes it, in the stream's own integers.
fn pcm(path: &Path, bits: u32) -> Vec<i64> {
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-f", "s32le", "-"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{path:?}");
    out.stdout
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| i64::from(i32::from_le_bytes(*b) >> (32 - bits)))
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
fn alac_gain_matches_what_ffmpeg_made() {
    if !ffmpeg(&["-version"]) {
        return;
    }
    let apple = run("afconvert", &["-h"]);
    let dir = std::env::temp_dir().join(format!("baken-headroom-alac-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // (encoder, rate, channels, bits)
    let mut cases = vec![
        (false, 44100, 2, 16),
        (false, 48000, 2, 24),
        (false, 44100, 1, 16),
    ];
    if apple {
        cases.extend([
            (true, 44100, 2, 16),
            (true, 96000, 1, 24),
            (true, 48000, 2, 32),
        ]);
    }
    let mut files = Vec::new();
    for &(by_apple, rate, channels, bits) in &cases {
        let by = if by_apple { "apple" } else { "ffmpeg" };
        let path = dir.join(format!("{by}-{rate}-{channels}ch-{bits}bit.m4a"));
        let made = if by_apple {
            apple_source(&path, rate, channels, bits)
        } else {
            ffmpeg_source(&path, rate, channels, bits)
        };
        assert!(made, "{path:?}");
        files.push(path);
    }

    let analyses = analyze(&files);
    let before: Vec<Vec<i64>> = files
        .iter()
        .zip(&cases)
        .map(|(path, case)| pcm(path, case.3))
        .collect();
    // The reference: what 4.18.0 ran for the same gain. ffmpeg's encoder
    // writes 24 bits for a 32-bit source, so that case has none.
    let mut references = Vec::new();
    for ((a, path), &(.., bits)) in analyses.iter().zip(&files).zip(&cases) {
        assert!(a.needs_gain(), "{path:?}");
        assert!(!headroom::gains_with_ffmpeg(a), "{path:?}");
        let reference = path.with_extension("ffmpeg.m4a");
        let fmt = if bits == 16 { "s16p" } else { "s32p" };
        let volume = format!("volume={}dB", a.effective_gain);
        assert!(ffmpeg(&[
            "-i",
            path.to_str().unwrap(),
            "-af",
            &volume,
            "-c:a",
            "alac",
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
    for i in 0..files.len() {
        let (path, bits) = (&files[i], cases[i].3);
        let ours = pcm(path, bits);

        let gain = 10f64.powf(analyses[i].effective_gain / 20.0);
        let (min, max) = (-(1i64 << (bits - 1)), (1i64 << (bits - 1)) - 1);
        let exact: Vec<i64> = before[i]
            .iter()
            .map(|&s| ((s as f64 * gain).round_ties_even() as i64).clamp(min, max))
            .collect();
        assert!(ours == exact, "{path:?}: not the source times the gain");

        if bits <= 24 {
            let theirs = pcm(&references[i], bits);
            assert_eq!(ours.len(), theirs.len(), "{path:?}");
            let worst = ours.iter().zip(&theirs).map(|(a, b)| (a - b).abs()).max();
            assert!(worst.unwrap() <= 1, "{path:?}: {worst:?} LSB");
            assert!((after[i].input_i - reference[i].input_i).abs() < 0.05);
            assert!((after[i].input_tp - reference[i].input_tp).abs() < 0.05);
        }
        assert!((after[i].input_tp - -0.5).abs() < 0.05, "{path:?}");

        if apple {
            let wav = path.with_extension("apple.wav");
            let format = format!("LEI{bits}");
            let (from, to) = (path.to_str().unwrap(), wav.to_str().unwrap());
            assert!(run("afconvert", &["-f", "WAVE", "-d", &format, from, to]));
            assert!(pcm(&wav, bits) == ours, "{path:?}: Apple's decoder");
        }
        let file = std::fs::read(path).unwrap();
        assert!(file.windows(11).any(|w| w == b"Bake'n Deck"), "{path:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
