//! A transcode with LAME's library and no ffmpeg (issue #418): a WAV made
//! here goes through the native path. Skips without the library, unless
//! `BAKEN_TEST_REQUIRE_LAME` is set (CI's Windows job, with the DLL beside
//! the test binary). `BAKEN_TEST_LIBMP3LAME` names a build of it to load.

use baken_core::cdjsafe;
use std::io::Write;

/// One second of a 1 kHz tone, 16-bit stereo at 48 kHz, so the resampler
/// runs too.
fn write_wav(path: &std::path::Path) {
    let rate: u32 = 48_000;
    let mut data = Vec::new();
    for n in 0..rate {
        let s = ((n as f64 * 1000.0 / rate as f64 * std::f64::consts::TAU).sin() * 16_000.0) as i16;
        data.extend(s.to_le_bytes());
        data.extend(s.to_le_bytes());
    }
    let mut f = std::fs::File::create(path).unwrap();
    f.write_all(b"RIFF").unwrap();
    f.write_all(&(36 + data.len() as u32).to_le_bytes())
        .unwrap();
    f.write_all(b"WAVEfmt ").unwrap();
    f.write_all(&16u32.to_le_bytes()).unwrap();
    f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
    f.write_all(&2u16.to_le_bytes()).unwrap();
    f.write_all(&rate.to_le_bytes()).unwrap();
    f.write_all(&(rate * 4).to_le_bytes()).unwrap();
    f.write_all(&4u16.to_le_bytes()).unwrap();
    f.write_all(&16u16.to_le_bytes()).unwrap();
    f.write_all(b"data").unwrap();
    f.write_all(&(data.len() as u32).to_le_bytes()).unwrap();
    f.write_all(&data).unwrap();
}

#[test]
fn a_wav_transcodes_with_lame_alone() {
    if let Some(path) = std::env::var_os("BAKEN_TEST_LIBMP3LAME").filter(|p| !p.is_empty()) {
        cdjsafe::set_libmp3lame(path);
    }
    match cdjsafe::lame_version() {
        Ok(version) => eprintln!("transcoding with {version}"),
        Err(why) if std::env::var_os("BAKEN_TEST_REQUIRE_LAME").is_some() => panic!("{why}"),
        Err(why) => {
            eprintln!("{why}, skipping");
            return;
        }
    }
    let dir = std::env::temp_dir().join(format!("baken-cdjsafe-lame-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // nothing may fall back to ffmpeg
    baken_core::set_tools(baken_core::Tools {
        ffmpeg: dir.join("no-ffmpeg"),
        ffprobe: dir.join("no-ffprobe"),
    });
    let src = dir.join("tone.wav");
    let out = dir.join("tone.mp3");
    write_wav(&src);
    let shift = cdjsafe::transcode(&src, &out).unwrap().shift;
    let header = cdjsafe::lead_samples(&mut std::fs::File::open(&out).unwrap());
    let len = std::fs::metadata(&out).unwrap().len();
    std::fs::remove_dir_all(&dir).unwrap();

    assert_eq!(shift, 2257.0 / 44100.0);
    assert_eq!(header, Some(1152));
    // 320 kbps for a little over a second
    assert!((40_000..50_000).contains(&len), "{len} bytes");
}
