//! `PVDI` (vocal positions, `.2EX`) masking.
//!
//! Like `PSSI`, rekordbox keeps the section in clear text in the local
//! library and masks it on a stick: the first word after the section header
//! (offset 0x0c) goes from `0000` to `8000`, and every point byte is XORed
//! with the `PSSI` pattern, indexed by the byte's offset in the section,
//! plus 0x30. The count does not enter the key. Measured on four tracks
//! (16,459 points) exported by rekordbox 7.3, issue #436.

use super::pssi::BASE;

const FLAGS: usize = 0x0c;
const POINTS: usize = 0x18;

/// Mask a section that is still in clear text; one that already says
/// `8000`, or anything else, is left as it is.
pub fn mask(section: &mut [u8]) {
    if section.len() < POINTS || section[FLAGS..FLAGS + 2] != [0, 0] {
        return;
    }
    section[FLAGS] = 0x80;
    for (i, b) in section.iter_mut().enumerate().skip(POINTS) {
        *b ^= BASE[i % 19].wrapping_add(0x30);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anlz::section::AnlzFile;
    use std::path::PathBuf;

    #[test]
    fn a_plain_section_is_masked_once() {
        let mut s = vec![0u8; POINTS + 24];
        s[..4].copy_from_slice(b"PVDI");
        mask(&mut s);
        assert_eq!(s[FLAGS..FLAGS + 2], [0x80, 0]);
        assert_eq!(
            s[POINTS..POINTS + 19],
            [
                0x1e, 0xdd, 0x1e, 0x19, 0x02, 0x19, 0x1b, 0x11, 0x19, 0x23, 0x18, 0x19, 0x24, 0x11,
                0xfb, 0x11, 0x1e, 0x2a, 0x15
            ]
        );
        assert_eq!(s[POINTS + 19..], s[POINTS..POINTS + 5]);
        let masked = s.clone();
        mask(&mut s);
        assert_eq!(s, masked);
    }

    /// rekordbox 7.3's own export of four tracks (not in git).
    #[test]
    fn masked_sections_match_rekordbox_export() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.claude/fixtures/rekordbox73-session-20261209");
        if !root.is_dir() {
            return;
        }
        for (local, stick) in [
            ("435-mp4", "P01A/000007B6"),
            ("436-pvdi", "P076/00016774"),
            ("437-firstbar", "P031/0000E711"),
            ("438-hotloop", "P06E/0001F5F6"),
        ] {
            let read = |p: PathBuf| AnlzFile::parse(&std::fs::read(p).unwrap()).unwrap();
            let mut ours = read(root.join("local").join(local).join("ANLZ0000.2EX"));
            let theirs = read(
                root.join("stick/PIONEER-hidden/USBANLZ")
                    .join(stick)
                    .join("ANLZ0000.2EX"),
            );
            let section = ours.find_mut(b"PVDI").unwrap();
            mask(&mut section.bytes);
            assert_eq!(
                section.bytes,
                theirs.find(b"PVDI").unwrap().bytes,
                "{local}"
            );
        }
    }
}
