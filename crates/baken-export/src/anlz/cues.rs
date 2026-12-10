//! Cue sections. rekordbox's local analysis files carry empty `PCOB`/`PCO2`
//! containers and rekordbox fills them from its database at export time;
//! `expressport` fills them from `POSITION_MARK` instead. Layouts were read
//! off a real export and are reproduced byte for byte by the tests.

use super::section::{section, AnlzFile, Section};
use crate::collection::{active_loop, Cue};

const HOT: u32 = 1;
const MEMORY: u32 = 0;
const NO_LOOP: u32 = 0xFFFF_FFFF;
/// `PCPT` status of an active loop; every other entry has 0.
const ACTIVE_LOOP: u32 = 4;
/// Hot cues A to H are `Num` 0..=7.
const HOT_CUES: i32 = 8;
/// A to C go into the `.DAT` `PCOB`, D to H into the `.EXT` one.
const DAT_HOT_CUES: i32 = 3;

fn ms(seconds: f64) -> u32 {
    (seconds * 1000.0).round() as u32
}

/// Split into (hot, memory). rekordbox writes each list in the reverse of
/// the XML `POSITION_MARK` order (its database order); the prev/next chain
/// in `PCPT` then simply follows list position. Verified on a real export
/// whose memory cues were neither ascending nor descending in time.
/// Hot cues past H, which an XML from another tool can carry, are dropped.
fn split(cues: &[Cue]) -> (Vec<&Cue>, Vec<&Cue>) {
    let (mut hot, mut mem): (Vec<&Cue>, Vec<&Cue>) = cues
        .iter()
        .filter(|c| c.num < HOT_CUES)
        .partition(|c| c.is_hot());
    hot.reverse();
    mem.reverse();
    (hot, mem)
}

fn cue_type(c: &Cue) -> u8 {
    if c.is_loop() {
        2
    } else {
        1
    }
}

fn loop_ms(c: &Cue) -> u32 {
    c.end.filter(|_| c.is_loop()).map(ms).unwrap_or(NO_LOOP)
}

/// `PCOB` (56-byte `PCPT` entries); the `.EXT` file keeps an empty one for
/// the memory list. The entry for `active` is marked as the active loop, the
/// way rekordbox marks one (the reference export's only loop).
fn pcob(list: u32, cues: &[&Cue], active: Option<&Cue>) -> Section {
    let mut p = Vec::with_capacity(12 + cues.len() * 56);
    p.extend_from_slice(&list.to_be_bytes());
    p.extend_from_slice(&0u16.to_be_bytes());
    p.extend_from_slice(&(cues.len() as u16).to_be_bytes());
    let memory_count = if list == MEMORY && !cues.is_empty() {
        cues.len() as u32 - 1
    } else {
        NO_LOOP
    };
    p.extend_from_slice(&memory_count.to_be_bytes());
    let n = cues.len();
    for (i, c) in cues.iter().enumerate() {
        p.extend_from_slice(b"PCPT");
        p.extend_from_slice(&0x1cu32.to_be_bytes());
        p.extend_from_slice(&0x38u32.to_be_bytes());
        p.extend_from_slice(&hot_number(c).to_be_bytes());
        let status = if active.is_some_and(|a| std::ptr::eq(a, *c)) {
            ACTIVE_LOOP
        } else {
            0
        };
        p.extend_from_slice(&status.to_be_bytes());
        p.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        let (first, last) = if list == HOT {
            (0xFFFF, 0xFFFF)
        } else {
            (
                if i == 0 { 0xFFFF } else { (i - 1) as u16 },
                if i + 1 == n { 0xFFFF } else { (i + 1) as u16 },
            )
        };
        p.extend_from_slice(&first.to_be_bytes());
        p.extend_from_slice(&last.to_be_bytes());
        p.push(cue_type(c));
        p.extend_from_slice(&[0x00, 0x03, 0xe8]);
        p.extend_from_slice(&ms(c.start).to_be_bytes());
        p.extend_from_slice(&loop_ms(c).to_be_bytes());
        p.extend_from_slice(&[0u8; 16]);
    }
    section(b"PCOB", 0x18, &p)
}

fn hot_number(c: &Cue) -> u32 {
    if c.is_hot() {
        c.num as u32 + 1
    } else {
        0
    }
}

/// The 16 colours of rekordbox's hot cue menu: the code the `.EXT` stores,
/// the colour the XML gives (the one rekordbox shows) and the colour bytes
/// after the code (the player's own palette). Read off rekordbox 7.2.18's
/// export of a hot cue in each colour (issue #236), except light blue and
/// cyan, which were not set there: their XML colours come from rekordbox's
/// menu and their bytes from the same player palette.
const HOT_CUE_COLOURS: [HotCueColour; 16] = [
    (0x01, (48, 90, 255), [0x00, 0x00, 0xff]),
    (0x05, (80, 180, 255), [0x00, 0x70, 0xff]),
    (0x09, (0, 224, 255), [0x00, 0xe0, 0xff]),
    (0x0e, (31, 163, 146), [0x00, 0xff, 0xa3]),
    (0x12, (16, 177, 118), [0x00, 0xff, 0x47]),
    (GREEN, (40, 226, 20), [0x1a, 0xff, 0x00]),
    (0x1a, (165, 225, 22), [0x80, 0xff, 0x00]),
    (0x1e, (180, 190, 4), [0xe6, 0xff, 0x00]),
    (0x20, (195, 175, 4), [0xff, 0xe8, 0x00]),
    (0x26, (224, 100, 27), [0xff, 0x5e, 0x00]),
    (0x2a, (230, 40, 40), [0xff, 0x00, 0x00]),
    (0x2d, (255, 18, 123), [0xff, 0x00, 0x45]),
    (0x31, (222, 68, 207), [0xff, 0x00, 0xa1]),
    (0x38, (180, 50, 255), [0xb3, 0x00, 0xff]),
    (0x3c, (170, 114, 255), [0x4d, 0x00, 0xff]),
    (0x3e, (100, 115, 255), [0x1a, 0x00, 0xff]),
];
const GREEN: u8 = 0x16;
/// `(code, XML colour, colour bytes)`.
type HotCueColour = (u8, (u8, u8, u8), [u8; 3]);
/// rekordbox's hot cue without a colour: code 0, green bytes.
const NO_COLOUR: [u8; 4] = [0, 0x1a, 0xff, 0x00];
/// rekordbox's hot cue loop without a colour: code 0, orange bytes. The XML
/// gives it [`LOOP_DEFAULT`], which is none of the menu's colours (rekordbox
/// 7.3's export, issue #438).
const NO_LOOP_COLOUR: [u8; 4] = [0, 0xff, 0x8c, 0x00];
const LOOP_DEFAULT: (u8, u8, u8) = (255, 140, 0);

/// Hot cue colour bytes `(code, r, g, b)` as rekordbox 7 writes them. The
/// XML colour names one of [`HOT_CUE_COLOURS`]; any other (an XML from
/// another tool) takes the nearest. Green goes out as [`NO_COLOUR`]: the XML
/// gives both green and no colour as 40/226/20, rekordbox wrote both forms
/// for a green hot cue, and both show green. A hot cue without a colour in
/// the XML gets the same. A loop without a colour is [`NO_LOOP_COLOUR`].
fn hot_colour(c: &Cue) -> [u8; 4] {
    if c.is_loop() && c.rgb.is_none_or(|rgb| rgb == LOOP_DEFAULT) {
        return NO_LOOP_COLOUR;
    }
    let Some((r, g, b)) = c.rgb else {
        return NO_COLOUR;
    };
    let distance = |(pr, pg, pb): (u8, u8, u8)| {
        let d = |x: u8, y: u8| (i32::from(x) - i32::from(y)).pow(2);
        d(r, pr) + d(g, pg) + d(b, pb)
    };
    let &(code, _, [dr, dg, db]) = HOT_CUE_COLOURS
        .iter()
        .min_by_key(|(_, xml, _)| distance(*xml))
        .expect("16 colours");
    if code == GREEN {
        NO_COLOUR
    } else {
        [code, dr, dg, db]
    }
}

/// `PCO2` for the `.EXT` file (88-byte `PCP2` entries, longer with a comment).
fn pco2(list: u32, cues: &[&Cue], bpm_for_loops: f64) -> Section {
    let mut p = Vec::new();
    p.extend_from_slice(&list.to_be_bytes());
    p.extend_from_slice(&(cues.len() as u16).to_be_bytes());
    p.extend_from_slice(&0u16.to_be_bytes());
    for c in cues {
        let comment: Vec<u8> = if c.name.is_empty() {
            Vec::new()
        } else {
            c.name
                .encode_utf16()
                .chain(std::iter::once(0))
                .flat_map(u16::to_be_bytes)
                .collect()
        };
        let len = 0x2c + comment.len() + 4 + 40;
        let mut e = Vec::with_capacity(len);
        e.extend_from_slice(b"PCP2");
        e.extend_from_slice(&0x10u32.to_be_bytes());
        e.extend_from_slice(&(len as u32).to_be_bytes());
        e.extend_from_slice(&hot_number(c).to_be_bytes());
        e.push(cue_type(c));
        e.extend_from_slice(&[0x00, 0x03, 0xe8]);
        e.extend_from_slice(&ms(c.start).to_be_bytes());
        e.extend_from_slice(&loop_ms(c).to_be_bytes());
        // The colour of a memory cue or loop; a hot cue's follows its comment.
        e.push(c.colour.filter(|_| list == MEMORY).unwrap_or(0));
        e.extend_from_slice(&[0x01, 0, 0, 0, 0, 0, 0]);
        let (num, den) = loop_fraction(c, bpm_for_loops);
        e.extend_from_slice(&num.to_be_bytes());
        e.extend_from_slice(&den.to_be_bytes());
        e.extend_from_slice(&(comment.len() as u32).to_be_bytes());
        e.extend_from_slice(&comment);
        e.extend_from_slice(&if list == HOT { hot_colour(c) } else { [0; 4] });
        e.resize(len, 0);
        p.extend_from_slice(&e);
    }
    section(b"PCO2", 0x14, &p)
}

/// Quantised loop length in beats, when the loop is a whole number of beats.
fn loop_fraction(c: &Cue, bpm: f64) -> (u16, u16) {
    match c.end {
        Some(end) if c.is_loop() && bpm > 0.0 => {
            let beats = (end - c.start) * bpm / 60.0;
            let rounded = beats.round();
            if rounded >= 1.0 && (beats - rounded).abs() < 0.02 {
                (rounded as u16, 1)
            } else {
                (0, 0)
            }
        }
        _ => (0, 0),
    }
}

/// Which analysis file the sections are for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Dat,
    Ext,
}

/// The cue sections of one analysis file in rekordbox's order: `PCOB` hot,
/// `PCOB` memory, and in the `.EXT` also `PCO2` hot and `PCO2` memory. The
/// `.DAT` `PCOB` holds hot cues A to C and the `.EXT` one D to H (its memory
/// list stays empty); `PCO2` lists them all. Verified on a real export with
/// hot cues A and G. The active loop is marked in the `.DAT` memory list only;
/// rekordbox's `PCP2` entry for it carries no flag.
pub fn sections(kind: Kind, cues: &[Cue], bpm: f64) -> Vec<Section> {
    let (hot, mem) = split(cues);
    let (dat_hot, ext_hot): (Vec<&Cue>, Vec<&Cue>) =
        hot.iter().copied().partition(|c| c.num < DAT_HOT_CUES);
    match kind {
        Kind::Dat => vec![
            pcob(HOT, &dat_hot, None),
            pcob(MEMORY, &mem, active_loop(cues)),
        ],
        Kind::Ext => vec![
            pcob(HOT, &ext_hot, None),
            pcob(MEMORY, &[], None),
            pco2(HOT, &hot, bpm),
            pco2(MEMORY, &mem, bpm),
        ],
    }
}

/// Replace the cue sections of `file` with ones generated from `cues`,
/// keeping rekordbox's section order.
pub fn splice(file: &mut AnlzFile, kind: Kind, cues: &[Cue], bpm: f64) {
    let mut fresh = sections(kind, cues, bpm).into_iter();
    for s in &mut file.sections {
        if matches!(&s.tag, b"PCOB" | b"PCO2") {
            if let Some(n) = fresh.next() {
                *s = n;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(start: f64, num: i32) -> Cue {
        Cue {
            start,
            num,
            rgb: if num >= 0 { Some((40, 226, 20)) } else { None },
            ..Default::default()
        }
    }

    #[test]
    fn unreal_hot_cues_match_fixture_bytes() {
        // From the reference export, track "Unreal": hot cues B@15.280 and C@30.280.
        let cues = [cue(15.280, 1), cue(30.280, 2)];
        let (hot, _) = split(&cues);
        let s = pcob(HOT, &hot, None);
        assert_eq!(
            &s.bytes[..24],
            &hex("50434f4200000018000000880000000100000002ffffffff")[..]
        );
        assert_eq!(&s.bytes[24..80], &hex("504350540000001c00000038000000030000000000010000ffffffff010003e800007648ffffffff00000000000000000000000000000000")[..]);
        let e = pco2(HOT, &hot, 128.0);
        assert_eq!(
            &e.bytes[..20],
            &hex("50434f3200000014000000c40000000100020000")[..]
        );
        assert_eq!(&e.bytes[20..108], &hex("50435032000000100000005800000003010003e800007648ffffffff00010000000000000000000000000000001aff0000000000000000000000000000000000000000000000000000000000000000000000000000000000")[..]);
    }

    #[test]
    fn hot_cues_past_c_go_to_the_ext_pcob() {
        // From the reference export, track "The Final GoodBye": hot cue A@0.048,
        // a memory cue and hot cue G@185.805.
        let mem = Cue {
            name: "1.1Bars".into(),
            start: 1.547,
            num: -1,
            ..Default::default()
        };
        let cues = [cue(0.048, 0), mem, cue(185.805, 6)];
        let dat = sections(Kind::Dat, &cues, 155.0);
        assert_eq!(dat[0].bytes, hex("50434f4200000018000000500000000100000001ffffffff504350540000001c00000038000000010000000000010000ffffffff010003e800000030ffffffff00000000000000000000000000000000"));
        assert_eq!(dat[1].bytes, hex("50434f420000001800000050000000000000000100000000504350540000001c00000038000000000000000000010000ffffffff010003e80000060bffffffff00000000000000000000000000000000"));
        let ext = sections(Kind::Ext, &cues, 155.0);
        assert_eq!(ext[0].bytes, hex("50434f4200000018000000500000000100000001ffffffff504350540000001c00000038000000070000000000010000ffffffff010003e80002d5cdffffffff00000000000000000000000000000000"));
        assert_eq!(ext[1].bytes, pcob(MEMORY, &[], None).bytes);
        // PCO2 lists both hot cues, G first
        let hot = &ext[2].bytes;
        assert_eq!(&hot[16..18], &[0, 2]);
        assert_eq!(&hot[32..36], &[0, 0, 0, 7]);
        assert_eq!(&hot[32 + 88..36 + 88], &[0, 0, 0, 1]);
    }

    #[test]
    fn hot_cues_past_h_are_dropped() {
        let cues = [cue(1.0, 7), cue(2.0, 8)];
        let ext = sections(Kind::Ext, &cues, 0.0);
        assert_eq!(&ext[0].bytes[18..20], &[0, 1]);
        assert_eq!(&ext[2].bytes[16..18], &[0, 1]);
        assert_eq!(
            sections(Kind::Dat, &cues, 0.0)[0].bytes,
            pcob(HOT, &[], None).bytes
        );
    }

    #[test]
    fn memory_chain_and_counts() {
        let cues: Vec<Cue> = [0.281, 15.281, 150.281]
            .iter()
            .map(|s| cue(*s, -1))
            .collect();
        let (_, mem) = split(&cues);
        let s = pcob(MEMORY, &mem, None);
        // type 0, 3 cues, memory_count 2
        assert_eq!(&s.bytes[12..24], &hex("000000000000000300000002")[..]);
        let entry = |i: usize| &s.bytes[24 + 56 * i..24 + 56 * (i + 1)];
        assert_eq!(&entry(0)[24..28], &hex("ffff0001")[..]);
        assert_eq!(&entry(1)[24..28], &hex("00000002")[..]);
        assert_eq!(&entry(2)[24..28], &hex("0001ffff")[..]);
        assert_eq!(
            u32::from_be_bytes(entry(0)[32..36].try_into().unwrap()),
            150281
        );
        assert_eq!(
            pcob(MEMORY, &[], None).bytes,
            hex("50434f4200000018000000180000000000000000ffffffff")
        );
    }

    #[test]
    fn comment_and_loop() {
        let c = Cue {
            name: "1.1Bars".into(),
            start: 0.080,
            num: -1,
            ..Default::default()
        };
        let e = pco2(MEMORY, &[&c], 0.0);
        assert_eq!(e.bytes.len(), 20 + 104);
        assert_eq!(
            &e.bytes[20 + 40..20 + 64],
            &hex("000000100031002e00310042006100720073000000000000")[..]
        );
        let l = Cue {
            kind: 4,
            start: 121.155,
            end: Some(126.904),
            num: -1,
            ..Default::default()
        };
        assert_eq!(loop_fraction(&l, 83.5), (8, 1));
        assert_eq!(pcob(MEMORY, &[&l], None).bytes[24 + 28], 2);
    }

    #[test]
    fn a_memory_cue_carries_its_colour() {
        let cue = |num: i32| Cue {
            start: 1.0,
            num,
            colour: Some(3),
            ..Default::default()
        };
        let plain = Cue {
            colour: None,
            ..cue(-1)
        };
        // the colour sits at 0x1c of the entry, which follows the 20-byte header
        let colour = |list: u32, c: &Cue| pco2(list, &[c], 0.0).bytes[20 + 0x1c];
        assert_eq!(colour(MEMORY, &cue(-1)), 3);
        assert_eq!(colour(MEMORY, &plain), 0);
        assert_eq!(colour(HOT, &cue(0)), 0);
        let (with, without) = (pco2(MEMORY, &[&cue(-1)], 0.0), pco2(MEMORY, &[&plain], 0.0));
        let other: Vec<usize> = (0..with.bytes.len())
            .filter(|&i| with.bytes[i] != without.bytes[i])
            .collect();
        assert_eq!(other, [20 + 0x1c]);
    }

    #[test]
    fn hot_cue_colours_follow_rekordbox() {
        let hot = |rgb| Cue {
            num: 0,
            rgb,
            ..Default::default()
        };
        // As rekordbox 7.2.18 wrote them for the XML colours (#236).
        for (rgb, bytes) in [
            ((222, 68, 207), [0x31, 0xff, 0x00, 0xa1]),
            ((48, 90, 255), [0x01, 0x00, 0x00, 0xff]),
            ((255, 18, 123), [0x2d, 0xff, 0x00, 0x45]),
            ((195, 175, 4), [0x20, 0xff, 0xe8, 0x00]),
            ((40, 226, 20), NO_COLOUR),
        ] {
            assert_eq!(hot_colour(&hot(Some(rgb))), bytes, "{rgb:?}");
        }
        // another tool's colour takes the nearest; no colour is rekordbox's default
        assert_eq!(
            hot_colour(&hot(Some((250, 0, 0)))),
            [0x2a, 0xff, 0x00, 0x00]
        );
        assert_eq!(hot_colour(&hot(Some((0, 255, 0)))), NO_COLOUR);
        assert_eq!(hot_colour(&hot(None)), NO_COLOUR);
        // a loop without a colour is orange, a coloured one follows the table (#438)
        let hot_loop = |rgb| Cue {
            kind: 4,
            end: Some(8.0),
            ..hot(rgb)
        };
        assert_eq!(hot_colour(&hot_loop(Some(LOOP_DEFAULT))), NO_LOOP_COLOUR);
        assert_eq!(hot_colour(&hot_loop(None)), NO_LOOP_COLOUR);
        assert_eq!(
            hot_colour(&hot_loop(Some((80, 180, 255)))),
            [0x05, 0x00, 0x70, 0xff]
        );
        assert_eq!(
            hot_colour(&hot(Some(LOOP_DEFAULT))),
            [0x26, 0xff, 0x5e, 0x00]
        );
    }

    /// rekordbox 7.3's export of a FLAC with two hot cue loops, A without a
    /// colour and B light blue (local fixture, #438): the hot `PCO2` we build
    /// equals rekordbox's up to the colour bytes of each entry; the 40 bytes
    /// after them are FLAC seek data (#210).
    #[test]
    fn hot_loop_colours_match_rekordbox_export() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.claude/fixtures/rekordbox73-session-20261209");
        let Ok(tracks) = std::fs::read_to_string(dir.join("tracks.xml")) else {
            return;
        };
        let xml = format!(
            "<DJ_PLAYLISTS><COLLECTION>{tracks}</COLLECTION><PLAYLISTS>\
             <NODE Type=\"0\" Name=\"ROOT\"></NODE></PLAYLISTS></DJ_PLAYLISTS>"
        );
        let lib = crate::collection::Library::parse(xml.as_bytes()).unwrap();
        let t = lib.track(66173373).unwrap();
        let file = dir.join("stick/PIONEER-hidden/USBANLZ/P06E/0001F5F6/ANLZ0000.EXT");
        let theirs = AnlzFile::parse(&std::fs::read(file).unwrap()).unwrap();
        let hot = |s: &&Section| &s.tag == b"PCO2" && s.bytes[0x0c..0x10] == HOT.to_be_bytes();
        let theirs = theirs.sections.iter().find(hot).unwrap();
        let ours = sections(Kind::Ext, &t.cues, t.grid_bpm());
        let ours = ours.iter().find(hot).unwrap();
        assert_eq!(ours.bytes.len(), theirs.bytes.len());
        for entry in [0x14, 0x14 + 0x58] {
            assert_eq!(
                ours.bytes[entry..entry + 0x30],
                theirs.bytes[entry..entry + 0x30]
            );
        }
        assert_eq!(theirs.bytes[0x14 + 0x58 + 0x2c..][..4], NO_LOOP_COLOUR);
    }

    /// rekordbox's own export of a hot cue in each colour (`Tape 3` and
    /// `Hollow Tube`, local fixture): every cue section we build from the XML
    /// equals rekordbox's, apart from the 40 bytes after the colour, which
    /// rekordbox fills with FLAC seek data (#210), and the one green hot cue
    /// rekordbox wrote with code 22 instead of 0.
    #[test]
    fn colours_match_rekordbox_export() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.claude/fixtures/hotcue-colours-20261008");
        let Ok(lib) = crate::collection::Library::load(&dir.join("collection.xml")) else {
            return;
        };
        fn masked(s: &Section) -> Vec<u8> {
            let mut b = s.bytes.clone();
            if &s.tag == b"PCO2" {
                let mut e = 0x14;
                while e + 0x30 <= b.len() {
                    let len = u32::from_be_bytes(b[e + 8..e + 12].try_into().unwrap()) as usize;
                    let l = u32::from_be_bytes(b[e + 0x28..e + 0x2c].try_into().unwrap()) as usize;
                    let colour = e + 0x2c + l;
                    if b[colour..colour + 4] == [GREEN, 0x1a, 0xff, 0x00] {
                        b[colour] = 0;
                    }
                    b[colour + 4..e + len].fill(0);
                    e += len;
                }
            }
            b
        }
        for (id, name) in [(13172647, "tape3"), (192695283, "hollowtube")] {
            let t = lib.track(id).unwrap();
            for (kind, ext) in [(Kind::Dat, "DAT"), (Kind::Ext, "EXT")] {
                let file = std::fs::read(dir.join(format!("{name}.{ext}"))).unwrap();
                let theirs = AnlzFile::parse(&file).unwrap();
                let theirs: Vec<&Section> = theirs
                    .sections
                    .iter()
                    .filter(|s| matches!(&s.tag, b"PCOB" | b"PCO2"))
                    .collect();
                let ours = sections(kind, &t.cues, t.grid_bpm());
                assert_eq!(ours.len(), theirs.len());
                for (i, (o, r)) in ours.iter().zip(theirs).enumerate() {
                    assert_eq!(masked(o), masked(r), "{name}.{ext} section {i}");
                }
            }
        }
    }

    #[test]
    fn active_loop_matches_fixture_bytes() {
        // From the reference export, track "inner universe": a memory cue at
        // 0.253 and an active loop 121.155 to 126.904 (PCPT status 4).
        let cue = Cue {
            start: 0.253,
            num: -1,
            ..Default::default()
        };
        let active = Cue {
            kind: 4,
            start: 121.155,
            end: Some(126.904),
            num: -1,
            marked: true,
            ..Default::default()
        };
        let dat = sections(Kind::Dat, &[cue.clone(), active.clone()], 83.5);
        assert_eq!(dat[1].bytes, hex("50434f420000001800000088000000000000000200000001504350540000001c00000038000000000000000400010000ffff0001020003e80001d9430001efb800000000000000000000000000000000504350540000001c000000380000000000000000000100000000ffff010003e8000000fdffffffff00000000000000000000000000000000"));
        // unmarked, the same loop is a plain memory loop
        let plain = Cue {
            marked: false,
            ..active
        };
        assert_eq!(
            &sections(Kind::Dat, &[cue, plain], 83.5)[1].bytes[40..44],
            &[0, 0, 0, 0]
        );
    }

    #[test]
    fn only_the_earliest_marked_memory_loop_is_active() {
        let marked = |start: f64, num: i32| Cue {
            kind: 4,
            start,
            end: Some(start + 4.0),
            num,
            marked: true,
            ..Default::default()
        };
        // a marked hot copy (as mixxx2rekordbox writes one) never counts
        let cues = [marked(60.0, -1), marked(30.0, -1), marked(10.0, 0)];
        let dat = sections(Kind::Dat, &cues, 128.0);
        let status = |i: usize| &dat[1].bytes[24 + 56 * i + 16..24 + 56 * i + 20];
        // memory list in reverse XML order: 30.0 first, then 60.0
        assert_eq!(status(0), &[0, 0, 0, 4]);
        assert_eq!(status(1), &[0, 0, 0, 0]);
        assert_eq!(&dat[0].bytes[24 + 16..24 + 20], &[0, 0, 0, 0]);
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
}
