//! `--artwork` (#235): the picture embedded in the audio goes onto the stick
//! as four thumbnails, the database rows point at them, a re-run leaves them
//! as they are, and `--prune` removes the ones no track uses any more.

use baken_core::CancelToken;
use baken_export::{export, plan, Options};
use image::{Rgb, RgbImage};
use std::path::{Path, PathBuf};

const FRAMES: u32 = 22050;

/// An AIFF of half a second of silence with an ID3 chunk holding `picture`
/// as its front cover (`APIC`, ID3v2.3), as tagging tools write them.
fn aiff_with_cover(path: &Path, picture: &[u8]) {
    let mut apic = vec![0u8];
    apic.extend_from_slice(b"image/png\0");
    apic.push(3); // front cover
    apic.push(0); // empty description
    apic.extend_from_slice(picture);
    let mut frame = b"APIC".to_vec();
    frame.extend_from_slice(&(apic.len() as u32).to_be_bytes());
    frame.extend_from_slice(&[0, 0]);
    frame.extend_from_slice(&apic);
    let size = frame.len() as u32;
    let mut id3 = b"ID3\x03\x00\x00".to_vec();
    id3.extend((0..4).rev().map(|i| ((size >> (7 * i)) & 0x7f) as u8));
    id3.extend_from_slice(&frame);

    let chunk = |id: &[u8], body: &[u8]| {
        let mut c = id.to_vec();
        c.extend_from_slice(&(body.len() as u32).to_be_bytes());
        c.extend_from_slice(body);
        if body.len() % 2 == 1 {
            c.push(0);
        }
        c
    };
    let mut comm = 2u16.to_be_bytes().to_vec();
    comm.extend_from_slice(&FRAMES.to_be_bytes());
    comm.extend_from_slice(&16u16.to_be_bytes());
    comm.extend_from_slice(&[0x40, 0x0e, 0xac, 0x44, 0, 0, 0, 0, 0, 0]); // 44100 Hz
    let mut ssnd = vec![0u8; 8];
    ssnd.resize(8 + FRAMES as usize * 4, 0);
    let mut body = b"AIFF".to_vec();
    body.extend(chunk(b"COMM", &comm));
    body.extend(chunk(b"SSND", &ssnd));
    body.extend(chunk(b"ID3 ", &id3));
    std::fs::write(path, chunk(b"FORM", &body)).unwrap();
}

fn png(w: u32, h: u32) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    RgbImage::from_pixel(w, h, Rgb([200, 40, 120]))
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

/// Two tracks in one playlist, the first with a cover, the second without.
fn library(name: &str) -> (PathBuf, Options) {
    let root = std::env::temp_dir().join(format!("baken-artwork-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (music, usb, anlz) = (root.join("music"), root.join("usb"), root.join("anlz"));
    for d in [&music, &usb, &anlz] {
        std::fs::create_dir_all(d).unwrap();
    }
    aiff_with_cover(&music.join("cover.aif"), &png(300, 200));
    aiff_with_cover(&music.join("plain.aif"), b"");
    let track = |id: u32, file: &str| {
        format!(
            r#"<TRACK TrackID="{id}" Name="{file}" Artist="A" Album="B" Kind="AIFF File" TotalTime="0" AverageBpm="120.00" SampleRate="44100" BitRate="1411" Location="file://localhost{}/{file}"><TEMPO Inizio="0.000" Bpm="120.00" Metro="4/4" Battito="1"/></TRACK>"#,
            music.display()
        )
    };
    let xml = root.join("collection.xml");
    std::fs::write(
        &xml,
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><DJ_PLAYLISTS Version="1.0.0"><COLLECTION Entries="2">{}{}</COLLECTION><PLAYLISTS><NODE Type="0" Name="ROOT" Count="2"><NODE Name="P" Type="1" KeyType="0" Entries="2"><TRACK Key="1"/><TRACK Key="2"/></NODE><NODE Name="Q" Type="1" KeyType="0" Entries="1"><TRACK Key="2"/></NODE></NODE></PLAYLISTS></DJ_PLAYLISTS>"#,
            track(1, "cover.aif"),
            track(2, "plain.aif")
        ),
    )
    .unwrap();
    let opts = Options {
        xml,
        device: usb,
        anlz_roots: vec![anlz],
        no_settings: true,
        generate_analysis: true,
        artwork: true,
        ..Default::default()
    };
    (root, opts)
}

fn art(opts: &Options, name: &str) -> PathBuf {
    opts.device.join("PIONEER/Artwork/00001").join(name)
}

#[test]
fn the_cover_goes_onto_the_stick_as_rekordbox_writes_it() {
    let (root, opts) = library("export");
    let p = plan(&opts).unwrap();
    assert!(p.artwork);
    let report = export(&p, &(), &CancelToken::new()).unwrap();
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!((report.artwork, report.artwork_unchanged), (1, 0));
    for (name, side) in [("a1.jpg", 80), ("a1_m.jpg", 240)] {
        let a = std::fs::read(art(&opts, name)).unwrap();
        let b = std::fs::read(art(&opts, &name.replacen('a', "b", 1))).unwrap();
        assert_eq!(a, b, "the b file holds the a file's bytes");
        let img = image::load_from_memory(&a).unwrap();
        assert_eq!((img.width(), img.height()), (side, side));
    }
    assert!(
        !art(&opts, "a2.jpg").exists(),
        "a track without a picture gets none"
    );

    // export.pdb names the small a file
    let pdb = std::fs::read(opts.device.join("PIONEER/rekordbox/export.pdb")).unwrap();
    let needle = b"/PIONEER/Artwork/00001/a1.jpg";
    assert!(pdb.windows(needle.len()).any(|w| w == needle));

    // nothing changed, nothing written
    let again = export(&plan(&opts).unwrap(), &(), &CancelToken::new()).unwrap();
    assert_eq!((again.artwork, again.artwork_unchanged), (1, 4));
    std::fs::remove_dir_all(&root).unwrap();
}

/// Beside audio that did not change, the stick's thumbnails are not made
/// again (#367): whatever the four files hold stays, and `export.pdb` goes on
/// naming them. New audio, or a missing file, makes them anew.
#[test]
fn artwork_beside_unchanged_audio_is_left_alone() {
    let (root, opts) = library("kept");
    export(&plan(&opts).unwrap(), &(), &CancelToken::new()).unwrap();
    let ours = std::fs::read(art(&opts, "a1.jpg")).unwrap();
    let names = ["a1.jpg", "a1_m.jpg", "b1.jpg", "b1_m.jpg"];
    let put_others = || {
        for name in names {
            std::fs::write(art(&opts, name), b"another tool's thumbnail").unwrap();
        }
    };
    let run = || export(&plan(&opts).unwrap(), &(), &CancelToken::new()).unwrap();
    let pdb_names_it = || {
        let pdb = std::fs::read(opts.device.join("PIONEER/rekordbox/export.pdb")).unwrap();
        let needle = b"/PIONEER/Artwork/00001/a1.jpg";
        pdb.windows(needle.len()).any(|w| w == needle)
    };

    put_others();
    let kept = run();
    assert_eq!((kept.artwork, kept.artwork_unchanged), (1, 4));
    for name in names {
        assert_eq!(
            std::fs::read(art(&opts, name)).unwrap(),
            b"another tool's thumbnail"
        );
    }
    assert!(pdb_names_it());

    // one of the four gone: all are made again
    std::fs::remove_file(art(&opts, "b1_m.jpg")).unwrap();
    let remade = run();
    assert_eq!((remade.artwork, remade.artwork_unchanged), (1, 0));
    assert_eq!(std::fs::read(art(&opts, "a1.jpg")).unwrap(), ours);

    // another cover in the audio: the file is copied, its artwork made anew
    // under the same id
    put_others();
    let music = root.join("music/cover.aif");
    aiff_with_cover(&music, &png(200, 300));
    let changed = run();
    assert_eq!(
        (changed.copied, changed.artwork, changed.artwork_unchanged),
        (1, 1, 0)
    );
    let new = std::fs::read(art(&opts, "a1.jpg")).unwrap();
    assert!(new != ours && new.starts_with(&[0xff, 0xd8]));
    assert!(pdb_names_it() && !art(&opts, "a2.jpg").exists());
    std::fs::remove_dir_all(&root).unwrap();
}

/// rekordbox can leave another track's cover in the `b` files (issue #470).
/// OneLibrary names those, so with it they are made to match the `a` files,
/// which keep whatever picture they hold.
#[test]
fn b_files_with_another_picture_are_replaced_for_onelibrary() {
    let (root, mut opts) = library("b-files");
    let run = |opts: &Options| {
        let report = export(&plan(opts).unwrap(), &(), &CancelToken::new()).unwrap();
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        (report.artwork, report.artwork_unchanged)
    };
    let read = |opts: &Options, name: &str| std::fs::read(art(opts, name)).unwrap();
    run(&opts);
    std::fs::write(art(&opts, "a1.jpg"), b"this track").unwrap();
    std::fs::write(art(&opts, "a1_m.jpg"), b"this track, medium").unwrap();
    std::fs::write(art(&opts, "b1.jpg"), b"that track").unwrap();
    std::fs::write(art(&opts, "b1_m.jpg"), b"that track, medium").unwrap();

    assert_eq!(run(&opts), (1, 4), "export.pdb does not name the b files");
    assert_eq!(read(&opts, "b1.jpg"), b"that track");

    opts.onelibrary = true;
    assert_eq!(run(&opts), (1, 2));
    for (a, b) in [("a1.jpg", "b1.jpg"), ("a1_m.jpg", "b1_m.jpg")] {
        assert!(read(&opts, a).starts_with(b"this track"));
        assert_eq!(read(&opts, a), read(&opts, b));
    }
    assert_eq!(run(&opts), (1, 4));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn prune_removes_artwork_no_track_uses() {
    let (root, mut opts) = library("prune");
    export(&plan(&opts).unwrap(), &(), &CancelToken::new()).unwrap();
    assert!(art(&opts, "a1.jpg").exists());
    // playlist Q holds only the track without a picture
    opts.playlists = vec!["Q".into()];
    opts.prune = true;
    let report = export(&plan(&opts).unwrap(), &(), &CancelToken::new()).unwrap();
    assert_eq!(report.artwork, 0);
    assert!(!opts.device.join("PIONEER/Artwork").join("00001").exists());
    std::fs::remove_dir_all(&root).unwrap();
}

/// A track keeps its artwork id when a new track with a picture comes before
/// it: its files stay as they are, and the new picture gets the next free id
/// (issue #290). Up to 4.9.0 ids followed the track order, so the new track
/// took id 1 and every file was written again.
#[test]
fn a_track_keeps_its_artwork_id_when_another_comes_first() {
    let (root, mut opts) = library("stable-ids");
    let music = root.join("music");
    aiff_with_cover(&music.join("new.aif"), &png(120, 120));
    let xml = std::fs::read_to_string(&opts.xml).unwrap();
    let new_track = format!(
        r#"<TRACK TrackID="3" Name="new.aif" Artist="C" Album="D" Kind="AIFF File" TotalTime="0" AverageBpm="120.00" SampleRate="44100" BitRate="1411" Location="file://localhost{}/new.aif"><TEMPO Inizio="0.000" Bpm="120.00" Metro="4/4" Battito="1"/></TRACK></COLLECTION>"#,
        music.display()
    );
    let xml = xml
        .replace("</COLLECTION>", &new_track)
        .replace(
            r#"<NODE Name="Q" Type="1" KeyType="0" Entries="1"><TRACK Key="2"/></NODE>"#,
            r#"<NODE Name="Q" Type="1" KeyType="0" Entries="2"><TRACK Key="3"/><TRACK Key="1"/></NODE>"#,
        );
    std::fs::write(&opts.xml, xml).unwrap();

    opts.playlists = vec!["P".into()];
    export(&plan(&opts).unwrap(), &(), &CancelToken::new()).unwrap();
    let first = std::fs::read(art(&opts, "a1.jpg")).unwrap();

    opts.playlists = vec!["Q".into()];
    let p = plan(&opts).unwrap();
    assert_eq!(p.artwork_ids.len(), 1);
    let report = export(&p, &(), &CancelToken::new()).unwrap();
    assert_eq!((report.artwork, report.artwork_unchanged), (2, 4));
    assert_eq!(std::fs::read(art(&opts, "a1.jpg")).unwrap(), first);
    assert_ne!(std::fs::read(art(&opts, "a2.jpg")).unwrap(), first);
    std::fs::remove_dir_all(&root).unwrap();
}

/// Tracks that stay on the stick add no artwork to the space a re-export
/// asks for, with or without a picture (issue #465).
#[cfg(unix)]
#[test]
fn a_re_export_sets_no_room_aside_for_artwork_on_the_stick() {
    let (root, mut opts) = library("space");
    export(&plan(&opts).unwrap(), &(), &CancelToken::new()).unwrap();
    let with = plan(&opts).unwrap().space_needed;
    opts.artwork = false;
    let without = plan(&opts).unwrap().space_needed;
    // the thumbnails of the one picture may grow to their upper bounds; the
    // track without one would add another 160 KiB
    assert!(with - without <= 160 << 10, "{with} {without}");
    std::fs::remove_dir_all(&root).unwrap();
}
