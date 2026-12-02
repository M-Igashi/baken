//! `PVBR` of MP3s against rekordbox's own (issue #400): the controlled set in
//! `.claude/fixtures/pvbr400/set` (not in git; single-bit variants of one
//! file, analysed by rekordbox 7.2.20). `BAKEN_PVBR_PAIRS` may name another
//! list of `mp3<TAB>DAT` lines. Returns early when neither is there.

use baken_export::anlz::rewrite::mp3_audio;
use baken_export::anlz::section::AnlzFile;
use std::path::{Path, PathBuf};

fn check(list: &Path) {
    let dir = list.parent().unwrap();
    let text = std::fs::read_to_string(list).unwrap();
    let mut wrong = Vec::new();
    let mut total = 0;
    for line in text.lines().filter(|l| !l.is_empty()) {
        let (mp3, dat) = line.split_once('\t').unwrap();
        let (mp3, dat) = (dir.join(mp3), dir.join(dat));
        let rekordbox = AnlzFile::parse(&std::fs::read(&dat).unwrap()).unwrap();
        let rekordbox = &rekordbox.find(b"PVBR").unwrap().bytes[12..];
        let ours = mp3_audio(&mp3).unwrap().pvbr();
        total += 1;
        if rekordbox != ours.as_slice() {
            wrong.push(mp3.display().to_string());
        }
    }
    assert!(total > 0);
    assert!(
        wrong.is_empty(),
        "{} of {total} differ: {wrong:#?}",
        wrong.len()
    );
}

#[test]
fn pvbr_matches_rekordbox() {
    let set = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../.claude/fixtures/pvbr400/set/pairs.tsv");
    if set.exists() {
        check(&set);
    }
    if let Some(list) = std::env::var_os("BAKEN_PVBR_PAIRS") {
        check(Path::new(&list));
    }
}
