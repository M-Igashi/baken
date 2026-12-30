//! Reading the `export.pdb` already on a stick: what a new export carries
//! over from it (issues #286, #289, #290), and nothing else. Rows a player
//! or rekordbox deleted stay on their pages with their presence bit cleared;
//! only live rows count.

use std::collections::{HashMap, HashSet};

use super::fixed::{self, Preferences};
use super::page::{HEAP_START, PAGE_LEN};
use super::string::decode;
use super::Export;

const TRACKS: u32 = 0;
const ARTISTS: u32 = 2;
const COLORS: u32 = 6;
const HISTORY_LISTS: u32 = 11;
const HISTORY_ENTRIES: u32 = 12;
const COLUMNS: u32 = 16;
const CATEGORIES: u32 = 17;
const SORTS: u32 = 18;
const PROPERTY: u32 = 19;

/// Play history a player recorded on the stick (tables 11 and 12). rekordbox
/// imports it from there. The export carries it into the new libraries for
/// the tracks that stay on the stick (issue #286). A OneLibrary player may
/// record it in `exportLibrary.db` instead (issue #468).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerHistory {
    /// Names of the live history lists, e.g. `HISTORY 001`.
    pub lists: Vec<String>,
    /// Live entries (one per play) over all lists.
    pub entries: usize,
    /// Plays of tracks the plan does not put on the stick, which cannot be
    /// carried over; set by [`crate::plan`].
    pub dropped: usize,
    /// `(id, name)` of each live list.
    list_rows: Vec<(u32, String)>,
    /// `(stick path of the track, list id, entry word)`; the path is `None`
    /// when no live track row has the entry's id. See [`position`] for the
    /// word.
    entry_rows: Vec<(Option<String>, u32, u32)>,
}

impl PlayerHistory {
    /// `None` when `pdb` holds no live history or does not parse.
    pub fn read(pdb: &[u8]) -> Option<Self> {
        let list_rows: Vec<(u32, String)> = live_rows(pdb, HISTORY_LISTS)?
            .into_iter()
            .filter_map(|row| Some((u32_at(row, 0)?, decode(row, 4)?.0)))
            .collect();
        let entries = live_rows(pdb, HISTORY_ENTRIES)?;
        if list_rows.is_empty() && entries.is_empty() {
            return None;
        }
        let paths: HashMap<u32, String> = track_rows(pdb)
            .into_iter()
            .map(|t| (t.id, t.path))
            .collect();
        let entry_rows: Vec<_> = entries
            .into_iter()
            .filter_map(|row| {
                let track = u32_at(row, 0)?;
                Some((paths.get(&track).cloned(), u32_at(row, 4)?, u32_at(row, 8)?))
            })
            .collect();
        Self::new(list_rows, entry_rows)
    }

    /// From `(id, name)` of each list and `(stick path, list id, entry index)`
    /// of each play. `None` without either.
    pub(crate) fn new(
        list_rows: Vec<(u32, String)>,
        entry_rows: Vec<(Option<String>, u32, u32)>,
    ) -> Option<Self> {
        (!list_rows.is_empty() || !entry_rows.is_empty()).then(|| PlayerHistory {
            lists: list_rows.iter().map(|(_, name)| name.clone()).collect(),
            entries: entry_rows.len(),
            dropped: 0,
            list_rows,
            entry_rows,
        })
    }

    /// The stick paths of a list's plays, in their order.
    fn plays(&self, list: u32) -> Vec<Option<&str>> {
        let mut plays: Vec<_> = self
            .entry_rows
            .iter()
            .filter(|(_, l, _)| *l == list)
            .map(|(path, _, index)| (index & 0xffff, path.as_deref()))
            .collect();
        plays.sort_by_key(|&(index, _)| index);
        plays.into_iter().map(|(_, path)| path).collect()
    }

    /// Adds the lists of the stick's other library. rekordbox 7.3 copies a
    /// history from one to the other, so a list with the same name and the
    /// same plays is the same set and stays out. A list whose id is taken
    /// gets the next free one.
    pub(crate) fn merge(&mut self, other: Self) {
        for (list, name) in &other.list_rows {
            let plays = other.plays(*list);
            if self
                .list_rows
                .iter()
                .any(|(l, n)| n == name && self.plays(*l) == plays)
            {
                continue;
            }
            let id = if self.list_rows.iter().any(|(l, _)| l == list) {
                let ids = self.list_rows.iter().chain(&other.list_rows);
                ids.map(|(l, _)| *l).max().unwrap_or(0) + 1
            } else {
                *list
            };
            self.list_rows.push((id, name.clone()));
            self.lists.push(name.clone());
            let rows = other.entry_rows.iter().filter(|(_, l, _)| l == list);
            self.entry_rows
                .extend(rows.map(|(path, _, index)| (path.clone(), id, *index)));
        }
        self.entries = self.entry_rows.len();
    }

    /// Put the history into `model`, each play moved to the id its track has
    /// there (matched by stick path). Plays of tracks `model` lacks are left
    /// out, the rest of a list is numbered again from 1 in its order with the
    /// high half of each word kept ([`position`]), and a list left without
    /// plays goes too. Returns the plays left out.
    pub fn carry_into(&self, model: &mut Export) -> usize {
        let ids: HashMap<&str, u32> = model
            .tracks
            .iter()
            .map(|t| (t.file_path.as_str(), t.id))
            .collect();
        model.history_lists.clear();
        model.history_entries.clear();
        for (list, name) in &self.list_rows {
            let mut plays: Vec<(u32, u32)> = self
                .entry_rows
                .iter()
                .filter(|(_, l, _)| l == list)
                .filter_map(|(path, _, word)| Some((*word, *ids.get(path.as_deref()?)?)))
                .collect();
            if plays.is_empty() {
                continue;
            }
            plays.sort_by_key(|&(word, _)| position(word));
            model.history_lists.push((*list, name.clone()));
            model.history_entries.extend(
                plays
                    .into_iter()
                    .zip(1..)
                    .map(|((word, track), n)| (track, *list, word - position(word) + n)),
            );
        }
        // Saturating: two lists sharing an id carry an entry once each.
        self.entries.saturating_sub(model.history_entries.len())
    }
}

/// The place of a play in its list: the low half of a history entry's third
/// word. rekordbox's name for the high half is an on-air flag, by rbxport's
/// reading; every entry seen so far has 0 there (issue #433).
fn position(word: u32) -> u32 {
    word & 0xFFFF
}

/// One play in a player's history, described by the stick's track row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryTrack {
    pub title: String,
    /// Empty when the track has no artist.
    pub artist: String,
    /// The audio file's path on the stick, from its root.
    pub path: String,
    /// Length in seconds.
    pub duration: u32,
}

/// A history list a player recorded on the stick (`HISTORY 001`), with its
/// plays in the order they were recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryList {
    pub name: String,
    /// `None` for a play whose track row is gone, kept so that the order of
    /// the others holds.
    pub plays: Vec<Option<HistoryTrack>>,
}

/// The play history on the stick, list by list in the order of their ids,
/// for reading a set back after a gig. The rows hold the order of the plays
/// only: no time and no player (issue #286). Empty when there is none or
/// `pdb` does not parse.
pub fn history(pdb: &[u8]) -> Vec<HistoryList> {
    let Some(lists) = live_rows(pdb, HISTORY_LISTS) else {
        return Vec::new();
    };
    let entries = live_rows(pdb, HISTORY_ENTRIES).unwrap_or_default();
    let artists = artist_names(pdb);
    let tracks: HashMap<u32, HistoryTrack> = track_rows(pdb)
        .into_iter()
        .map(|t| {
            let artist = artists.get(&t.artist_id).cloned().unwrap_or_default();
            let track = HistoryTrack {
                title: t.title,
                artist,
                path: t.path,
                duration: t.duration,
            };
            (t.id, track)
        })
        .collect();
    let mut lists: Vec<(u32, String)> = lists
        .into_iter()
        .filter_map(|row| Some((u32_at(row, 0)?, decode(row, 4)?.0)))
        .collect();
    lists.sort_by_key(|&(id, _)| id);
    lists
        .into_iter()
        .map(|(id, name)| {
            let mut plays: Vec<(u32, u32)> = entries
                .iter()
                .filter_map(|row| Some((u32_at(row, 0)?, u32_at(row, 4)?, u32_at(row, 8)?)))
                .filter(|&(_, list, _)| list == id)
                .map(|(track, _, word)| (position(word), track))
                .collect();
            plays.sort_by_key(|&(position, _)| position);
            HistoryList {
                name,
                plays: plays
                    .into_iter()
                    .map(|(_, track)| tracks.get(&track).cloned())
                    .collect(),
            }
        })
        .collect()
}

/// Artist names by id.
fn artist_names(pdb: &[u8]) -> HashMap<u32, String> {
    live_rows(pdb, ARTISTS)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|r| Some((u32_at(r, 4)?, artist_name(r)?)))
        .collect()
}

/// The name in an artist row, whose offset follows the string at 0x08: one
/// byte (subtype 0x60) or, for a name further into the row, two at the next
/// even position (0x64). That string is empty in most files; rekordbox 7.3 is
/// reported to put a copy of the name there when it merges a stick's two
/// libraries (issue #469).
fn artist_name(row: &[u8]) -> Option<String> {
    let end = 8 + decode(row, 8)?.1;
    let offset = match u16_at(row, 0)? {
        0x60 => *row.get(end)? as usize,
        0x64 => u16_at(row, end.next_multiple_of(2))?,
        _ => return None,
    };
    Some(decode(row, offset)?.0)
}

/// [`Preferences`] as the stick's `export.pdb` holds them, with the parts it
/// holds in a form baken does not know (or not at all) left at rekordbox's
/// defaults and named in the second value. `None` when `pdb` does not parse.
pub fn preferences(pdb: &[u8]) -> Option<(Preferences, Vec<&'static str>)> {
    u32_at(pdb, 0x08).filter(|&n| n > PROPERTY)?;
    let mut prefs = Preferences::default();
    let mut unreadable = Vec::new();

    let colors = live_rows(pdb, COLORS).and_then(|rows| {
        let mut c: Vec<(u8, String)> = rows
            .into_iter()
            .map(|r| {
                let id = *r.get(4)?;
                (r.get(..4)? == [0; 4] && r.get(5..8)? == [id, 0, 0])
                    .then(|| Some((id, decode(r, 8)?.0)))?
            })
            .collect::<Option<_>>()?;
        c.sort_by_key(|&(id, _)| id);
        c.iter().map(|&(id, _)| id).eq(1..=8).then_some(c)
    });
    match colors {
        Some(c) => prefs.colors = c,
        None => unreadable.push("colour names"),
    }

    let columns = live_rows(pdb, COLUMNS).and_then(|rows| {
        rows.into_iter()
            .map(|r| Some((u16_at(r, 0)? as u16, u16_at(r, 2)? as u16, decode(r, 4)?.0)))
            .collect::<Option<Vec<_>>>()
            .filter(|c| !c.is_empty() && distinct(c.iter().map(|c| c.0)))
    });
    match columns {
        Some(c) => prefs.columns = c,
        None => unreadable.push("browse columns"),
    }

    // Bytes 1, 3 and 7 are the high bytes of small numbers in every row seen.
    let small = |r: &[u8]| -> Option<[u8; 8]> {
        let r: [u8; 8] = r.get(..8)?.try_into().ok()?;
        (r[1] == 0 && r[3] == 0 && r[7] == 0).then_some(r)
    };
    for (table, what, slot) in [
        (CATEGORIES, fixed::CATEGORY_LIST, &mut prefs.categories),
        (SORTS, fixed::SORT_LIST, &mut prefs.sorts),
    ] {
        let rows = live_rows(pdb, table).and_then(|rows| {
            rows.into_iter()
                .map(small)
                .collect::<Option<Vec<_>>>()
                // Byte 2 is the row's id, OneLibrary's primary key.
                .filter(|rows| !rows.is_empty() && distinct(rows.iter().map(|r| r[2])))
        });
        match rows {
            Some(rows) => *slot = rows,
            None => unreadable.push(what),
        }
    }

    let colour = live_rows(pdb, PROPERTY).and_then(|rows| match rows.as_slice() {
        [r] if u16_at(r, 0) == Some(0x0280) => match r.get(8..12)? {
            &[0, colour, 0, 0] => Some(colour),
            _ => None,
        },
        _ => None,
    });
    match colour {
        Some(c) => prefs.display = [0, c, 0, 0],
        None => unreadable.push("background colour"),
    }
    Some((prefs, unreadable))
}

/// The artwork id of every track on the stick that has one, by stick path,
/// so that a track keeps its id and its files stay as they are (issue #290).
pub fn artwork_ids(pdb: &[u8]) -> HashMap<String, u32> {
    track_rows(pdb)
        .into_iter()
        .filter(|t| t.artwork_id != 0)
        .map(|t| (t.path, t.artwork_id))
        .collect()
}

/// The stick path of every track in the stick's `export.pdb`.
pub(crate) fn track_paths(pdb: &[u8]) -> HashSet<String> {
    track_rows(pdb).into_iter().map(|t| t.path).collect()
}

struct TrackRow {
    id: u32,
    artwork_id: u32,
    artist_id: u32,
    duration: u32,
    title: String,
    path: String,
}

/// The live track rows' id, artwork id, artist id, length, title (string 17)
/// and stick path (string 20). Rows of another layout are passed over.
fn track_rows(pdb: &[u8]) -> Vec<TrackRow> {
    live_rows(pdb, TRACKS)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|r| {
            (u16_at(r, 0)? == 0x24).then_some(())?;
            Some(TrackRow {
                id: u32_at(r, 0x48)?,
                artwork_id: u32_at(r, 0x1c)?,
                artist_id: u32_at(r, 0x44)?,
                duration: u16_at(r, 0x54)? as u32,
                // A title that does not decode must not cost the row its
                // path, which the carried history and artwork depend on.
                title: u16_at(r, 0x5e + 2 * 17)
                    .and_then(|o| decode(r, o))
                    .map(|d| d.0)
                    .unwrap_or_default(),
                path: decode(r, u16_at(r, 0x5e + 2 * 20)?)?.0,
            })
        })
        .collect()
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn u16_at(b: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize)
}

/// The live rows of `table`, following its page chain from the file header.
/// `None` when the table is not listed or a page lies outside the file.
fn live_rows(pdb: &[u8], table: u32) -> Option<Vec<&[u8]>> {
    let tables = u32_at(pdb, 0x08)? as usize;
    let (first, last) = (0..tables.min(64)).find_map(|i| {
        let o = 0x1c + 16 * i;
        (u32_at(pdb, o)? == table).then(|| Some((u32_at(pdb, o + 8)?, u32_at(pdb, o + 12)?)))?
    })?;
    let mut rows = Vec::new();
    let mut index = first as usize;
    for _ in 0..pdb.len() / PAGE_LEN {
        let page = pdb.get(index * PAGE_LEN..(index + 1) * PAGE_LEN)?;
        if page[0x1b] & 0x40 == 0 && u32_at(page, 0x08)? == table {
            let n = (page[0x18] as usize | (page[0x19] as usize) << 8) & 0x1fff;
            for r in 0..n {
                let base = PAGE_LEN.checked_sub((r / 16) * 36)?;
                if u16_at(page, base.checked_sub(4)?)? >> (r % 16) & 1 == 0 {
                    continue;
                }
                let off = u16_at(page, base.checked_sub(6 + 2 * (r % 16))?)?;
                rows.push(page.get(HEAP_START + off..)?);
            }
        }
        if index == last as usize {
            return Some(rows);
        }
        index = u32_at(page, 0x0c)? as usize;
    }
    None
}

/// Whether no id comes twice. A table with a repeated id is damaged, and
/// its rows would collide on OneLibrary's primary keys.
fn distinct<T: Eq + std::hash::Hash>(ids: impl Iterator<Item = T>) -> bool {
    let mut seen = std::collections::HashSet::new();
    ids.into_iter().all(|id| seen.insert(id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdb::rows::TrackRow as Row;

    fn fixture(name: &str) -> Option<Vec<u8>> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.claude/fixtures")
            .join(name);
        std::fs::read(path).ok()
    }

    const STICK: &str = "JPHFAREKORD-20260918/PIONEER/rekordbox/export.pdb";

    /// Both forms of either subtype: the string before the offset empty, and
    /// a copy of the name (issue #469).
    #[test]
    fn artist_names_are_found_behind_the_first_string() {
        let row = |subtype: u8, rest: &[u8]| {
            let mut r = vec![subtype, 0, 0, 0, 7, 0, 0, 0];
            r.extend_from_slice(rest);
            artist_name(&r)
        };
        assert_eq!(row(0x60, b"\x03\x0a\x09Alx").as_deref(), Some("Alx"));
        assert_eq!(row(0x60, b"\x09Alx\x0d\x09Alx").as_deref(), Some("Alx"));

        let name = "x".repeat(260);
        let long = [&[0x40, 0x08, 0x01, 0x00], name.as_bytes()].concat();
        let old = [&[0x03, 0x00, 0x0c, 0x00], &long[..]].concat();
        assert_eq!(row(0x64, &old).as_ref(), Some(&name));
        let copied = [&long[..], &[0x14, 0x01, 0x00, 0x00], &long].concat();
        assert_eq!(row(0x64, &copied).as_ref(), Some(&name));
        // a first string of odd length
        assert_eq!(
            row(0x64, b"\x0bAlex\x00\x10\x00\x0bAlex").as_deref(),
            Some("Alex")
        );

        assert_eq!(row(0x60, b"\x03"), None);
        assert_eq!(row(0x61, b"\x03\x0a\x09Alx"), None);
    }

    #[test]
    fn a_fresh_export_has_no_history_and_the_defaults() {
        let pdb = super::super::write(&Export::default()).unwrap();
        assert_eq!(PlayerHistory::read(&pdb), None);
        assert_eq!(PlayerHistory::read(&[]), None);
        assert_eq!(preferences(&pdb), Some((Preferences::default(), vec![])));
        assert_eq!(preferences(&[]), None);
        assert!(artwork_ids(&pdb).is_empty());
    }

    /// The reference stick: the owner's CDJ-2000NXS2 recorded one list with
    /// 24 plays; the table also holds dead rows (`NOISYROOMS 001`).
    #[test]
    fn reads_the_history_a_player_recorded() {
        let Some(pdb) = fixture(STICK) else {
            eprintln!("fixture missing, skipping");
            return;
        };
        let h = PlayerHistory::read(&pdb).unwrap();
        assert_eq!(
            (h.lists.as_slice(), h.entries),
            (&["HISTORY 001".to_string()][..], 24)
        );
        assert!(h
            .entry_rows
            .iter()
            .all(|(path, list, _)| path.is_some() && *list == 1));
        assert_eq!(
            h.entry_rows.iter().map(|e| e.2).collect::<Vec<_>>(),
            (1..=24).collect::<Vec<_>>()
        );
    }

    /// A set read back for a tracklist: plays in their order with title,
    /// artist, path and length; a play whose track row is gone stays as
    /// `None`; lists come in id order.
    #[test]
    fn history_reads_each_play_with_its_track() {
        let track = |id, artist_id, title: &str, path: &str| Row {
            id,
            artist_id,
            duration_seconds: 300 + id as u16,
            title: title.into(),
            file_path: path.into(),
            ..Default::default()
        };
        let model = Export {
            tracks: vec![
                track(1, 7, "Inception Report", "/Contents/a.flac"),
                track(2, 0, "Yellow", "/Contents/b.flac"),
            ],
            artists: vec![(7, "Rødhåd".into())],
            history_lists: vec![(2, "HISTORY 002".into()), (1, "HISTORY 001".into())],
            history_entries: vec![(2, 1, 2), (1, 1, 1), (9, 1, 3), (1, 2, 1)],
            ..Default::default()
        };
        let lists = history(&super::super::write(&model).unwrap());
        let names: Vec<&str> = lists.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, ["HISTORY 001", "HISTORY 002"]);
        let first = &lists[0].plays;
        assert_eq!(first.len(), 3);
        assert_eq!(
            first[0],
            Some(HistoryTrack {
                title: "Inception Report".into(),
                artist: "Rødhåd".into(),
                path: "/Contents/a.flac".into(),
                duration: 301,
            })
        );
        assert_eq!(
            first[1]
                .as_ref()
                .map(|t| (t.title.as_str(), t.artist.as_str())),
            Some(("Yellow", ""))
        );
        assert_eq!(first[2], None);
        assert_eq!(lists[1].plays.len(), 1);
        assert!(history(&[]).is_empty());
    }

    /// rekordbox's own rows on the reference stick: every play resolves, with
    /// the artist from the artists table.
    #[test]
    fn history_reads_rekordboxs_rows() {
        let Some(pdb) = fixture(STICK) else {
            return;
        };
        let lists = history(&pdb);
        assert_eq!(lists.len(), 1);
        let plays = &lists[0].plays;
        assert_eq!(plays.len(), 24);
        assert!(plays.iter().all(|p| p
            .as_ref()
            .is_some_and(|t| !t.title.is_empty() && !t.artist.is_empty() && t.duration > 0)));
        let first = plays[0].as_ref().unwrap();
        assert_eq!(
            (first.artist.as_str(), first.title.as_str(), first.duration),
            ("Rødhåd", "Inception Report", 383)
        );
    }

    /// Plays move to their tracks' new ids; plays of a track not in the new
    /// model are left out and the rest numbered again.
    #[test]
    fn history_follows_the_tracks_to_their_new_ids() {
        let Some(pdb) = fixture(STICK) else {
            return;
        };
        let h = PlayerHistory::read(&pdb).unwrap();
        // the first play's track (139 on the stick) is not in the new model
        let first = h.entry_rows[0].0.clone().unwrap();
        let mut model = Export {
            tracks: h
                .entry_rows
                .iter()
                .filter_map(|(path, _, _)| path.clone())
                .filter(|p| *p != first)
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .zip(1..)
                .map(|(file_path, id)| Row {
                    id,
                    file_path,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let dropped = h.carry_into(&mut model);
        let left = h
            .entry_rows
            .iter()
            .filter(|e| e.0.as_deref() == Some(first.as_str()))
            .count();
        assert_eq!(dropped, left);
        assert_eq!(model.history_lists, [(1, "HISTORY 001".to_string())]);
        assert_eq!(model.history_entries.len(), 24 - left);
        assert!(model
            .history_entries
            .iter()
            .zip(1..)
            .all(|(&(_, list, index), n)| list == 1 && index == n));
        // and back out of the pdb it is written to
        let again = PlayerHistory::read(&super::super::write(&model).unwrap()).unwrap();
        assert_eq!(again.entries, 24 - left);
        assert_eq!(again.lists, ["HISTORY 001"]);
    }

    /// A flag in the high half of the word neither changes the order nor gets
    /// lost on the way into the new library (issue #433).
    #[test]
    fn history_order_ignores_the_high_half_and_keeps_it() {
        const FLAG: u32 = 0x1_0000;
        let track = |id, name: &str| Row {
            id,
            title: name.into(),
            file_path: format!("/Contents/{name}"),
            ..Default::default()
        };
        let model = Export {
            tracks: vec![track(1, "a"), track(2, "b"), track(3, "c"), track(4, "d")],
            history_lists: vec![(1, "HISTORY 001".into())],
            history_entries: vec![(1, 1, FLAG + 1), (2, 1, 2), (3, 1, FLAG + 3), (4, 1, 4)],
            ..Default::default()
        };
        let pdb = super::super::write(&model).unwrap();
        let titles: Vec<String> = history(&pdb)
            .remove(0)
            .plays
            .into_iter()
            .map(|p| p.unwrap().title)
            .collect();
        assert_eq!(titles, ["a", "b", "c", "d"]);
        // without the second track, and with new ids
        let mut next = Export {
            tracks: vec![track(7, "a"), track(8, "c"), track(9, "d")],
            ..Default::default()
        };
        assert_eq!(PlayerHistory::read(&pdb).unwrap().carry_into(&mut next), 1);
        assert_eq!(
            next.history_entries,
            [(7, 1, FLAG + 1), (8, 1, FLAG + 2), (9, 1, 3)]
        );
    }

    /// The owner renamed four colours and set up the category and sort lists
    /// in rekordbox; all of it is on the stick and nowhere in the XML.
    #[test]
    fn reads_the_preferences_rekordbox_wrote() {
        let Some(pdb) = fixture(STICK) else {
            return;
        };
        let (prefs, unreadable) = preferences(&pdb).unwrap();
        assert!(unreadable.is_empty());
        let names: Vec<&str> = prefs.colors.iter().map(|(_, n)| n.as_str()).collect();
        assert_eq!(
            names,
            ["Pink", "High", "Mid-high", "Mid-low", "Low", "Aqua", "Blue", "Purple"]
        );
        assert_eq!(
            prefs.changed(),
            ["colour names", "category list", "sort list"]
        );
        assert_eq!(prefs.columns, Preferences::default().columns);
        assert_eq!((prefs.categories.len(), prefs.sorts.len()), (22, 17));
        // written back, they read the same
        let ours = super::super::write(&Export {
            preferences: prefs.clone(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(preferences(&ours), Some((prefs, vec![])));
        // rekordbox's empty export has the defaults baken writes
        let empty = fixture("JPHFAREKORD-20260918/PIONEER/rekordbox/export-empty.pdb").unwrap();
        assert_eq!(preferences(&empty), Some((Preferences::default(), vec![])));
    }

    /// rekordbox 7.2.18's export to a journaled HFS+ stick (#287): every
    /// analysis and artwork path in its `export.pdb` is the one baken builds
    /// under `.PIONEER`, and the audio stays in `/Contents`.
    #[test]
    fn rekordbox_on_hfs_plus_writes_what_baken_builds_under_the_hidden_root() {
        use crate::layout::Root;
        let Some(pdb) = fixture("hfsplus-rekordbox-20261106/.PIONEER/rekordbox/export.pdb") else {
            return;
        };
        let tracks = live_rows(&pdb, TRACKS).unwrap();
        assert_eq!(tracks.len(), 35);
        for r in tracks {
            let string = |i: usize| decode(r, u16_at(r, 0x5e + 2 * i).unwrap()).unwrap().0;
            let (analyze, file) = (string(14), string(20));
            assert!(file.starts_with("/Contents/"), "{file}");
            let dir = crate::anlz::hash::anlz_dir(Root::Hidden, &file);
            assert_eq!(analyze, format!("{dir}/ANLZ0000.DAT"));
        }
        let artwork = live_rows(&pdb, 13).unwrap();
        assert_eq!(artwork.len(), 23);
        for r in artwork {
            let id = u32_at(r, 0).unwrap();
            assert_eq!(
                decode(r, 4).unwrap().0,
                crate::artwork::path(Root::Hidden, id, 'a', false)
            );
        }
    }

    #[test]
    fn reads_the_artwork_ids_by_stick_path() {
        let Some(pdb) = fixture(STICK) else {
            return;
        };
        let ids = artwork_ids(&pdb);
        // 455 images for 455 tracks, one each (#235)
        assert_eq!(ids.len(), 455);
        assert!(ids.keys().all(|p| p.starts_with("/Contents/")));
        let mut unique: Vec<u32> = ids.values().copied().collect();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 455);
    }

    /// A row count the page cannot hold used to underflow (issue #330).
    #[test]
    fn a_corrupt_row_count_reads_as_no_table() {
        let mut pdb = super::super::write(&Export::default()).unwrap();
        for page in pdb.as_chunks_mut::<PAGE_LEN>().0.iter_mut().skip(1) {
            page[0x18] = 0xff;
            page[0x19] |= 0x1f;
        }
        assert_eq!(PlayerHistory::read(&pdb), None);
        assert_eq!(
            preferences(&pdb).map(|(p, _)| p),
            Some(Preferences::default())
        );
        assert!(artwork_ids(&pdb).is_empty());
    }

    #[test]
    fn ids_are_distinct_or_not() {
        assert!(distinct([1, 2, 3].into_iter()));
        assert!(!distinct([1, 2, 1].into_iter()));
    }
}
