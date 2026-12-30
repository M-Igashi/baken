//! A cdjsafe MP3 plays later than its source by exactly the shift `transcode`
//! reports, as rekordbox and the players decode both (issue #374): a click
//! lands that much later, and no sample is cut. The sources are made with
//! ffmpeg on `PATH` (returns early without it); the transcode itself runs
//! without ffmpeg whenever LAME's library is found (issue #415).

use baken_core::cdjsafe;
use baken_core::decode::decode_with;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Four seconds of silence with a click every half second, encoded with
/// `codec_args`. A lossless file at another rate than 44.1 kHz gets its
/// clicks at that rate, so that none is smeared by ffmpeg's own resampling.
fn encode(path: &Path, codec_args: &[&str]) -> bool {
    let rate = match codec_args {
        ["-c:a", "flac" | "pcm_s24le" | "alac", "-ar", rate, ..] => rate.parse().unwrap(),
        _ => 44100,
    };
    Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg(format!(
            "aevalsrc=if(eq(mod(n\\,{})\\,{})\\,0.9\\,0):s={rate}:d=4",
            rate / 2,
            rate / 4
        ))
        .args(codec_args)
        .arg(path)
        .status()
        .is_ok_and(|s| s.success())
}

/// Seconds to the peak of the first click, as `decode_with` hands it out.
fn first_click(path: &Path) -> f64 {
    let mut mono = Vec::new();
    let mut rate = 0;
    let ext = path.extension().and_then(|e| e.to_str());
    decode_with(std::fs::File::open(path).unwrap(), ext, |buf, r, ch| {
        rate = r;
        mono.extend(buf.chunks(ch).map(|f| f.iter().sum::<f32>().abs()));
    })
    .unwrap();
    let window = &mono[..rate as usize / 2];
    let peak = window.iter().cloned().fold(0.0, f32::max);
    window.iter().position(|&x| x == peak).unwrap() as f64 / f64::from(rate)
}

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("baken-cdjsafe-timing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_transcode_keeps_the_source_timeline() {
    let dir = temp_dir();
    // Shift in samples, and the tolerance in seconds: two samples, or one of
    // an 8 kHz source. An MP3 source whose header frame rekordbox plays
    // (issue #400) leads by that frame already: 1105. Whether it does depends
    // on the ffmpeg writing it (9.1 copies the audio frame's header byte, 9.0
    // and older do not), so `None` reads it from the file.
    let lossless = Some(2257);
    let stereo = ["-ac", "2"];
    let sources: [(&str, &[&str], Option<u32>, f64); 10] = [
        ("lossless.flac", &["-c:a", "flac"], lossless, 2.0 / 44100.0),
        // Other rates are resampled; the click stays where it is in time.
        (
            "48k.flac",
            &["-c:a", "flac", "-ar", "48000"],
            lossless,
            1.0 / 44100.0,
        ),
        (
            "96k.wav",
            &["-c:a", "pcm_s24le", "-ar", "96000"],
            lossless,
            1.0 / 44100.0,
        ),
        (
            "88k.m4a",
            &["-c:a", "alac", "-ar", "88200"],
            lossless,
            1.0 / 44100.0,
        ),
        (
            "22k.flac",
            &["-c:a", "flac", "-ar", "22050"],
            lossless,
            1.0 / 44100.0,
        ),
        (
            "mono.flac",
            &["-c:a", "flac", "-ac", "1"],
            lossless,
            2.0 / 44100.0,
        ),
        (
            "lame-vbr.mp3",
            &["-c:a", "libmp3lame", "-q:a", "2"],
            None,
            2.0 / 44100.0,
        ),
        (
            "lame-cbr.mp3",
            &["-c:a", "libmp3lame", "-b:a", "192k"],
            None,
            2.0 / 44100.0,
        ),
        (
            "aac.m4a",
            &["-c:a", "aac", "-b:a", "256k"],
            lossless,
            2.0 / 44100.0,
        ),
        // MPEG-2.5 with an Info frame: silence in front instead of a shift
        (
            "lame-8k.mp3",
            &["-c:a", "libmp3lame", "-ar", "8000", "-b:a", "32k"],
            Some(0),
            1.0 / 8000.0,
        ),
    ];
    // With LAME's library here nothing may go through ffmpeg.
    // `BAKEN_TEST_LIBMP3LAME` names another build of it to try.
    if let Some(path) = std::env::var_os("BAKEN_TEST_LIBMP3LAME").filter(|p| !p.is_empty()) {
        cdjsafe::set_libmp3lame(path);
    }
    match cdjsafe::lame_version() {
        Ok(version) => {
            eprintln!("transcoding with {version}");
            baken_core::set_tools(baken_core::Tools {
                ffmpeg: dir.join("no-ffmpeg"),
                ffprobe: dir.join("no-ffprobe"),
            });
        }
        Err(why) => eprintln!("{why}: transcoding with ffmpeg"),
    }
    let mut checked = 0;
    for (name, args, expected, tolerance) in sources {
        let src = dir.join(name);
        let args = &[args, &stereo[..usize::from(!args.contains(&"-ac")) * 2]].concat();
        if !encode(&src, args) {
            eprintln!("ffmpeg cannot write {name}, skipping it");
            continue;
        }
        let out = dir.join(format!("{name}.cdjsafe.mp3"));
        let made = cdjsafe::transcode(&src, &out).unwrap();
        assert_eq!(made.errors, None, "{name}");
        let shift = made.shift;
        assert_eq!(cdjsafe::shift_of(&out), Some(shift), "{name}: no note");
        assert_eq!(cdjsafe::shift_of(&src), None);
        let expected = expected.unwrap_or_else(|| {
            let lead = cdjsafe::lead_samples(&mut std::fs::File::open(&src).unwrap());
            2257 - lead.unwrap_or(0)
        });
        assert_eq!(shift, expected as f64 / 44100.0, "{name}");
        // rekordbox plays the new MP3's own header frame, whatever ffmpeg wrote it
        let header = cdjsafe::lead_samples(&mut std::fs::File::open(&out).unwrap());
        assert_eq!(header, Some(1152), "{name}");
        let (before, after) = (first_click(&src), first_click(&out));
        eprintln!("{name}: click at {before:.6} s, {after:.6} s in the MP3, shift {shift:.6}");
        assert!(
            (before + shift - after).abs() <= tolerance,
            "{name}: click at {before:.5} s in the source, {after:.5} s in the MP3, shift {shift:.5}"
        );
        checked += 1;
    }
    if checked == 0 {
        eprintln!("ffmpeg not available, skipping");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
