use clap::{Args, Parser, Subcommand};
use std::path::{Path, PathBuf};

use baken_core::cdjsafe::check::Player;
use baken_core::headroom::{
    self, GainMode, TpTargetMode, DEFAULT_TARGET_TRUE_PEAK, SPLIT_TARGET_TRUE_PEAK_HIGH,
    SPLIT_TARGET_TRUE_PEAK_LOW,
};

/// Bake'n Deck — rekordbox → CDJ prep toolkit.
///
/// What you prep is what plays on the deck: bakes loudness gain into audio
/// files (headroom) and Key+BPM sort order into playlists (rbsort), so
/// rekordbox software-only features survive the USB export to CDJs.
#[derive(Parser, Debug)]
#[command(name = "baken", version, about, long_about = None, arg_required_else_help = true)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Analyze loudness and apply gain adjustment without a limiter.
    ///
    /// Run `baken headroom` with no arguments for interactive mode in the
    /// current directory (cd into your music folder first, or pass the
    /// folder as an argument). Provide paths or any flag to run in
    /// non-interactive (scriptable) mode.
    Headroom(HeadroomArgs),
    /// Sort rekordbox playlists by Alphanumeric key (1A to 12B) then BPM, in place in the exported XML.
    ///
    /// Every playlist keeps its name and folder position; only the track order
    /// inside each one changes. Point rekordbox's "rekordbox xml" Imported
    /// Library at the file once, then re-export and re-run whenever your
    /// playlists change.
    Rbsort(RbsortArgs),
    /// Transcode rekordbox playlists to CDJ-safe MP3s (320 kbps CBR, 44.1 kHz)
    /// with cues and beatgrid carried over via new XML playlists.
    ///
    /// Pre-NXS2 CDJs only play MP3 reliably. cdjsafe re-encodes every track in
    /// the chosen playlists (all of them by default) to 320 kbps CBR MP3 @
    /// 44.1 kHz (sources already matching that profile are copied
    /// byte-identically), and emits an updated XML where each new track is a
    /// fresh entry that inherits the source's beatgrid (TEMPO) and cue points
    /// (POSITION_MARK) verbatim. Import the XML in rekordbox and use "Import to
    /// Collection" — no re-analysis needed.
    Cdjsafe(CdjsafeArgs),
    /// Write a rekordbox USB export straight from collection.xml:
    /// export.pdb, the analysis files, audio and My Settings, without launching
    /// rekordbox.
    ///
    /// Tracks must have been analysed in rekordbox once (their beat grid and
    /// waveform are copied from rekordbox's local analysis cache); cues and
    /// playlists come from the XML. The My Settings files are copied from
    /// rekordbox's settings directory and are required unless --no-settings is
    /// given (DEVSETTING.DAT and the DJ profile djprofile.nxs only when
    /// present).
    #[cfg(feature = "expressport")]
    Expressport(ExpressportArgs),
}

#[cfg(feature = "expressport")]
#[derive(Args, Debug)]
pub struct ExpressportArgs {
    /// Exported rekordbox XML (File > Export Collection in xml format)
    #[arg(value_name = "XML")]
    pub xml: PathBuf,

    /// Root of the USB stick to write (e.g. /Volumes/MYUSB).
    #[arg(long, value_name = "DIR")]
    pub device: PathBuf,

    /// Playlist to export; repeat for several. Nested: "Folder/Playlist".
    /// Omitted: every TrackID-referenced playlist in the XML.
    #[arg(long, value_name = "PATH")]
    pub playlist: Vec<String>,

    /// rekordbox analysis directory (PIONEER/USBANLZ) when auto-detection fails; repeatable.
    #[arg(long, value_name = "DIR")]
    pub anlz_dir: Vec<PathBuf>,

    /// Directory holding MYSETTING.DAT, MYSETTING2.DAT, DJMMYSETTING.DAT and,
    /// optionally, DEVSETTING.DAT, djprofile.nxs, and the custom jog image
    /// rekordbox_customimage.jpeg (default: rekordbox's own settings directory).
    #[arg(long, value_name = "DIR")]
    pub settings_dir: Option<PathBuf>,

    /// Write no My Settings, no djprofile.nxs, and no custom jog image: the
    /// player keeps its own settings.
    #[arg(long, conflicts_with = "settings_dir")]
    pub no_settings: bool,

    /// Device name shown on the player (default: the device directory name).
    #[arg(long, value_name = "NAME")]
    pub device_name: Option<String>,

    /// Transcode every track to 320 kbps CBR MP3 (CDJ-safe) on the way, reusing the source analysis.
    #[arg(long)]
    pub cdjsafe: bool,

    /// Compute the analysis files (waveforms) from the audio for tracks rekordbox never
    /// analysed, instead of leaving them out. Grid and cues still come from the XML; phrase
    /// analysis cannot be generated. Tracks with a rekordbox analysis are still copied.
    #[arg(long)]
    pub generate_analysis: bool,

    /// Delete audio and analysis files on the stick that this export does not reference.
    #[arg(long)]
    pub prune: bool,

    /// Also write OneLibrary (exportLibrary.db) for the CDJ-3000X, XDJ-AZ, OPUS-QUAD and
    /// OMNIS-DUO, which do not read export.pdb. Checked on an XDJ-AZ so far.
    #[arg(long)]
    pub onelibrary: bool,

    /// Put the picture embedded in each audio file on the stick as its artwork (MP3, FLAC,
    /// AIFF and M4A; not WAV): four small JPEG files per track.
    #[arg(long)]
    pub artwork: bool,

    /// My Tags from a JSON file (rekordbox's XML has none): its columns and tags, and each
    /// track's tags by XML TrackID. Written to exportExt.pdb, and with --onelibrary to
    /// OneLibrary too. Format in the README.
    #[arg(long, value_name = "FILE")]
    pub my_tags: Option<PathBuf>,

    /// The player's browse menu from a JSON file: the categories it lists and the keys it
    /// sorts by, in the file's order (set per stick in rekordbox, not in the XML). Without
    /// it the stick keeps its lists. Format in the README.
    #[arg(long, value_name = "FILE")]
    pub browse: Option<PathBuf>,

    /// Resolve everything and print what would be written, without touching the stick.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args, Debug)]
pub struct HeadroomArgs {
    /// Files, directories, or glob patterns to process. Defaults to current directory.
    pub paths: Vec<String>,

    /// Delivery True Peak ceiling in dBTP (default: -0.5). 0 or below.
    #[arg(
        long,
        value_name = "DB",
        allow_hyphen_values = true,
        value_parser = ceiling,
        conflicts_with = "tp_split_bitrate"
    )]
    pub tp_target: Option<f64>,

    /// Restore the legacy bitrate-dependent ceiling (-0.5 dBTP for ≥256 kbps,
    /// -1.0 dBTP for <256 kbps). Mirrors AES TD1008 pre-encode recommendations.
    #[arg(long)]
    pub tp_split_bitrate: bool,

    /// Only raise quiet files toward the ceiling; leave files above it
    /// untouched (pre-3.3 behaviour). By default loud files are lowered to
    /// the ceiling as well, so every track ends up at the same True Peak.
    #[arg(long)]
    pub boost_only: bool,

    /// Apply lossless gain adjustment (default in non-interactive mode)
    #[arg(long, conflicts_with = "no_lossless")]
    pub lossless: bool,

    /// Skip lossless gain adjustment
    #[arg(long)]
    pub no_lossless: bool,

    /// Accepted and ignored so scripts written for 3.x keep running: nothing is
    /// re-encoded for gain any more (issue #141).
    #[arg(long, hide = true)]
    pub reencode: bool,

    #[arg(long, hide = true)]
    pub no_reencode: bool,

    /// Create backup before processing (optional DIR; default: <target>/backup)
    #[arg(long, value_name = "DIR", num_args = 0..=1, default_missing_value = "", value_parser = optional_path)]
    pub backup: Option<PathBuf>,

    /// Generate CSV report at PATH (default: <target>/baken_report_<timestamp>.csv)
    #[arg(long, value_name = "PATH", num_args = 0..=1, default_missing_value = "", conflicts_with = "no_report", value_parser = optional_path)]
    pub report: Option<PathBuf>,

    /// Skip CSV report
    #[arg(long)]
    pub no_report: bool,

    /// Analyze files only, do not modify anything
    #[arg(long)]
    pub analyze_only: bool,

    /// Skip checking for new versions on startup
    #[arg(long)]
    pub no_update_check: bool,
}

/// clap's built-in PathBuf parser rejects empty input, which made the bare
/// `--backup` / `--report` forms fail even though `default_missing_value = ""`
/// is what marks "flag given, no value". An empty PathBuf means "use the default".
fn optional_path(s: &str) -> Result<PathBuf, String> {
    Ok(PathBuf::from(s))
}

/// An existing folder with audio in it that baken did not make as a backup.
fn holds_music(dir: &Path) -> bool {
    dir.is_dir()
        && !dir.join(headroom::BACKUP_MARKER).exists()
        && !headroom::scan_audio_files(dir).is_empty()
}

/// A ceiling above 0 dBTP would turn every file up into clipping.
fn ceiling(s: &str) -> Result<f64, String> {
    match s.parse::<f64>() {
        Ok(db) if db.is_finite() && db <= 0.0 => Ok(db),
        Ok(_) => Err("the ceiling has to be 0 dBTP or below".into()),
        Err(e) => Err(e.to_string()),
    }
}

impl HeadroomArgs {
    /// `--backup` and `--report` take an optional value, so in
    /// `baken headroom --backup ~/Music/Set` the folder is the option's value
    /// and no path is left: the run would rewrite the current directory and
    /// put its backup into the music folder. Catch the forms that can only
    /// be that mistake.
    pub fn check(&self) -> Result<(), String> {
        if !self.paths.is_empty() {
            return Ok(());
        }
        let hint = |flag: &str, value: &Path| {
            format!(
                "{flag} took {} as its value, which left no files to process. \
                 Put the path first: baken headroom {} {flag}",
                value.display(),
                value.display()
            )
        };
        if let Some(dir) = self.backup.as_deref().filter(|d| holds_music(d)) {
            return Err(hint("--backup", dir));
        }
        if let Some(path) = self.report.as_deref().filter(|p| p.is_dir()) {
            return Err(hint("--report", path));
        }
        Ok(())
    }

    /// Returns true if any non-interactive option or path was provided.
    pub fn is_non_interactive(&self) -> bool {
        !self.paths.is_empty()
            || self.lossless
            || self.no_lossless
            || self.reencode
            || self.no_reencode
            || self.backup.is_some()
            || self.report.is_some()
            || self.no_report
            || self.analyze_only
            || self.tp_target.is_some()
            || self.tp_split_bitrate
            || self.boost_only
    }

    /// Resolve the True Peak target mode from CLI flags.
    ///
    /// Precedence: explicit `--tp-target` overrides everything; `--tp-split-bitrate`
    /// switches to the legacy split; otherwise the uniform default
    /// (`DEFAULT_TARGET_TRUE_PEAK`) is used.
    pub fn tp_mode(&self) -> TpTargetMode {
        if let Some(t) = self.tp_target {
            TpTargetMode::Uniform(t)
        } else if self.tp_split_bitrate {
            TpTargetMode::SplitBitrate(SPLIT_TARGET_TRUE_PEAK_HIGH, SPLIT_TARGET_TRUE_PEAK_LOW)
        } else {
            TpTargetMode::Uniform(DEFAULT_TARGET_TRUE_PEAK)
        }
    }

    pub fn gain_mode(&self) -> GainMode {
        if self.boost_only {
            GainMode::BoostOnly
        } else {
            GainMode::Normalize
        }
    }

    /// Whether lossless processing is enabled in non-interactive mode (default: true).
    pub fn lossless_enabled(&self) -> bool {
        !self.no_lossless
    }

    /// Whether CSV report should be generated in non-interactive mode (default: true).
    pub fn report_enabled(&self) -> bool {
        !self.no_report
    }
}

#[derive(Args, Debug)]
pub struct CdjsafeArgs {
    /// Exported rekordbox XML (File > Export Collection in xml format)
    #[arg(value_name = "XML")]
    pub xml: PathBuf,

    /// Playlist to convert or check; repeat for several. Top-level playlists:
    /// just the name; nested: '/'-separate folder/playlist names (e.g.
    /// "Sets/Friday"). Omitted: every TrackID-referenced playlist in the XML,
    /// except the ones an earlier run wrote. A track in several playlists is
    /// converted once.
    #[arg(long, value_name = "PATH")]
    pub playlist: Vec<String>,

    /// Directory to write the CDJ-safe MP3 files into (created if missing).
    #[arg(long, value_name = "DIR", required_unless_present = "check")]
    pub out_dir: Option<PathBuf>,

    /// Output XML path. Optional — defaults to the input filename with "-out"
    /// appended to the stem, in the same directory.
    #[arg(long, short, value_name = "PATH", conflicts_with = "check")]
    pub output: Option<PathBuf>,

    /// Write nothing: probe every track and print what a pre-NXS2 player
    /// (CDJ-2000NXS, CDJ-900NXS), a CDJ-2000NXS2 and a CDJ-3000 will do with
    /// it, going by Pioneer's operating instructions. With more than one
    /// playlist, only the tracks that need a look are listed. Exits with 1
    /// when a player refuses a track, or a track is missing or cannot be read.
    #[arg(long, conflicts_with = "out_dir")]
    pub check: bool,

    /// With --check: the players to check against instead of those three,
    /// repeatable. One of pre-NXS2 (or CDJ-2000NXS, CDJ-900NXS),
    /// CDJ-2000NXS2, CDJ-3000, CDJ-3000X, XDJ-1000MK2, XDJ-XZ, XDJ-RX3,
    /// XDJ-AZ, OPUS-QUAD, OMNIS-DUO, or `all`.
    #[arg(long = "player", value_name = "MODEL", conflicts_with = "out_dir", value_parser = player)]
    pub players: Vec<PlayerChoice>,
}

#[derive(Clone, Copy, Debug)]
pub enum PlayerChoice {
    All,
    One(Player),
}

fn player(s: &str) -> Result<PlayerChoice, String> {
    if s.eq_ignore_ascii_case("all") {
        return Ok(PlayerChoice::All);
    }
    Player::from_name(s).map(PlayerChoice::One).ok_or_else(|| {
        let known: Vec<&str> = Player::ALL.iter().map(|p| p.label()).collect();
        format!("unknown player; one of {}, or all", known.join(", "))
    })
}

#[derive(Args, Debug)]
pub struct RbsortArgs {
    /// Exported rekordbox XML (File > Export Collection in xml format).
    /// Sorted in place unless --output is given.
    #[arg(value_name = "XML")]
    pub xml: PathBuf,

    /// Sort only this playlist. Top-level playlists: just the name
    /// (e.g. "MyPlaylist"); nested: '/'-separate folder/playlist names
    /// (e.g. "Folder/SubFolder/MyPlaylist"). Omitted: every TrackID-referenced
    /// playlist in the XML is sorted.
    #[arg(long, value_name = "PATH")]
    pub playlist: Option<String>,

    /// Write the result here instead of overwriting the input XML.
    #[arg(long, short, value_name = "PATH")]
    pub output: Option<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headroom(args: &[&str]) -> Result<HeadroomArgs, clap::Error> {
        let argv = ["baken", "headroom"].iter().chain(args);
        match Cli::try_parse_from(argv)?.command {
            Command::Headroom(args) => Ok(args),
            _ => unreachable!(),
        }
    }

    #[test]
    fn the_ceiling_is_zero_or_below() {
        assert_eq!(
            headroom(&["--tp-target", "-1.5"]).unwrap().tp_target,
            Some(-1.5)
        );
        assert_eq!(
            headroom(&["--tp-target", "0"]).unwrap().tp_target,
            Some(0.0)
        );
        for bad in ["3", "nan", "inf", "-inf", "loud"] {
            assert!(headroom(&["--tp-target", bad]).is_err(), "{bad}");
        }
    }

    /// Issue #319: `--backup <music folder>` leaves no path to process.
    #[test]
    fn a_music_folder_taken_as_the_backup_value_is_refused() {
        let dir = std::env::temp_dir().join(format!("baken-args-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.mp3"), b"").unwrap();
        let music = dir.to_str().unwrap();

        assert!(headroom(&["--backup", music]).unwrap().check().is_err());
        assert!(headroom(&["--report", music]).unwrap().check().is_err());
        assert!(headroom(&[music, "--backup"]).unwrap().check().is_ok());
        assert!(headroom(&["--backup", "new-folder"])
            .unwrap()
            .check()
            .is_ok());

        std::fs::write(dir.join(headroom::BACKUP_MARKER), b"").unwrap();
        assert!(headroom(&["--backup", music]).unwrap().check().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
