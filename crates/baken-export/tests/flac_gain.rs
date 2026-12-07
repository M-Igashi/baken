//! A FLAC that headroom gained without ffmpeg (issue #412) gets a valid
//! `PVB2` from expressport's frame walker (issue #219), which checks every
//! frame's CRC-16 on the way. Needs ffmpeg on `PATH` to make the source;
//! returns early without it.

use baken_core::headroom::{self, GainMode, TpTargetMode};
use baken_core::CancelToken;
use baken_export::anlz::flac;
use std::process::Command;

#[test]
fn a_gained_flac_gets_a_seek_table() {
    let dir = std::env::temp_dir().join(format!("baken-flac-gain-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("quiet.flac");
    let made = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("aevalsrc=0.1*sin(2*PI*440*t)+0.005*(random(0)-0.5):s=44100:d=20")
        .args(["-ac", "2", "-c:a", "flac", "-sample_fmt", "s16"])
        .arg(&path)
        .status()
        .is_ok_and(|s| s.success());
    if !made {
        return;
    }
    let cancel = CancelToken::new();
    let analysed = headroom::analyze(
        std::slice::from_ref(&path),
        TpTargetMode::Uniform(-0.5),
        GainMode::Normalize,
        &(),
        &cancel,
    )
    .unwrap();
    assert!(analysed.analyses[0].needs_gain());
    let applied = headroom::apply(&analysed.analyses, &dir, None, &(), &cancel);
    assert!(applied.failures.is_empty(), "{:?}", applied.failures);

    let table = flac::seek_table(&path).unwrap();
    assert!(!flac::is_stale(&table, &path).unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}
