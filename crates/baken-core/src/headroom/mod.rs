//! Loudness analysis and gain application (`baken headroom`).

mod alac;
mod analyzer;
mod flac;
mod pcm;
mod processor;
mod replaygain;
mod report;
mod scanner;
mod tags;
mod wav;

pub use analyzer::{
    decide, AudioAnalysis, Codec, Damage, Decision, DecodeErrors, GainMethod, GainMode,
    Measurement, TpTargetMode, DEFAULT_TARGET_TRUE_PEAK, GAIN_STEP, HIGH_BITRATE_THRESHOLD,
    MAX_PLAUSIBLE_LOUDNESS, MAX_PLAUSIBLE_TRUE_PEAK, SPLIT_TARGET_TRUE_PEAK_HIGH,
    SPLIT_TARGET_TRUE_PEAK_LOW,
};
pub use processor::{create_backup_dir, ensure_backup_dir, gains_with_ffmpeg, is_writable};
pub use report::{generate_csv, AnalysisSummary};
pub use scanner::{resolve_inputs, scan_audio_files, supported_extensions, BACKUP_MARKER};

use rayon::prelude::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::{CancelToken, Error, Progress, Result};

/// Result of [`analyze`]: analyses in input order, plus files that could not be read.
#[derive(Debug, Default)]
pub struct AnalyzeOutcome {
    pub analyses: Vec<AudioAnalysis>,
    pub failures: Vec<(PathBuf, Error)>,
    /// HE-AAC files, left out before measuring ([`Error::HeAac`]).
    pub he_aac: Vec<PathBuf>,
}

/// Result of [`apply`]. Files already written before a cancellation stay written.
#[derive(Debug, Default)]
pub struct ApplyOutcome {
    pub processed: usize,
    pub failures: Vec<(PathBuf, Error)>,
    pub cancelled: bool,
}

/// Measure one file without deciding anything: loudness, True Peak, bitrate
/// and codec from one in-process decode (symphonia feeding a BS.1770-4
/// analyzer). ffmpeg is only involved as the fallback for files symphonia
/// cannot open, so a front-end without the ffmpeg binaries still measures
/// every common format. Pair with [`decide`] to get the gain proposal, or
/// with [`AudioAnalysis::new`] for the full record.
/// [`analyze`] does exactly that for a whole list; this entry point exists
/// so a front-end can cache measurements and re-decide when the ceiling or
/// the mode changes, or when a new release changes the decision rules.
///
/// HE-AAC returns [`Error::HeAac`] without being measured (issue #268): its
/// gain cannot be changed, and symphonia decodes some of it without SBR, so
/// the peak would be read from the core band only.
pub fn measure(file: &Path) -> Result<Measurement> {
    if is_he_aac(file) {
        return Err(Error::HeAac);
    }
    analyzer::measure(file).map_err(Error::from)
}

/// Reads only the `moov` box and the first frames (or a 64 KiB window of a
/// raw ADTS stream), so checking every AAC file costs next to nothing.
fn is_he_aac(file: &Path) -> bool {
    scanner::is_aac(file) && mp3rgain::mp4meta::unsupported_audio_format(file) == Some("HE-AAC")
}

/// Measure loudness and True Peak for every file in parallel and decide the
/// gain method per file. `gain_mode` selects whether files above the ceiling
/// are lowered ([`GainMode::Normalize`]) or skipped ([`GainMode::BoostOnly`]).
/// HE-AAC files land in [`AnalyzeOutcome::he_aac`], not among the failures.
/// Returns `Error::Cancelled` if the token fires; a partial analysis is not
/// useful to anyone.
pub fn analyze(
    files: &[PathBuf],
    tp_mode: TpTargetMode,
    gain_mode: GainMode,
    progress: &dyn Progress,
    cancel: &CancelToken,
) -> Result<AnalyzeOutcome> {
    let done = AtomicUsize::new(0);
    // par_iter preserves input order in the collected Vec.
    let results: Vec<Option<(&PathBuf, Result<AudioAnalysis>)>> = files
        .par_iter()
        .map(|file| {
            if cancel.is_cancelled() {
                return None;
            }
            let result =
                measure(file).map(|m| AudioAnalysis::new(file, &m, decide(&m, tp_mode, gain_mode)));
            progress.on_file_done(done.fetch_add(1, Ordering::Relaxed) + 1, files.len(), file);
            Some((file, result))
        })
        .collect();

    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }

    let mut outcome = AnalyzeOutcome::default();
    for (file, result) in results.into_iter().flatten() {
        match result {
            Ok(a) => outcome.analyses.push(a),
            Err(Error::HeAac) => outcome.he_aac.push(file.clone()),
            Err(e) => outcome.failures.push((file.clone(), e)),
        }
    }
    Ok(outcome)
}

/// Apply the gain decided by [`analyze`] to each file in parallel, optionally
/// copying the original into `backup_dir` first (directory structure relative
/// to `base_dir` is preserved). A file listed twice is processed once.
pub fn apply(
    analyses: &[AudioAnalysis],
    base_dir: &Path,
    backup_dir: Option<&Path>,
    progress: &dyn Progress,
    cancel: &CancelToken,
) -> ApplyOutcome {
    let mut seen = std::collections::HashSet::new();
    let analyses: Vec<&AudioAnalysis> = analyses
        .iter()
        .filter(|a| seen.insert(scanner::same_file_key(&a.path)))
        .collect();
    let done = AtomicUsize::new(0);
    let results: Vec<Option<std::result::Result<(), (PathBuf, Error)>>> = analyses
        .par_iter()
        .map(|analysis| {
            if cancel.is_cancelled() {
                return None;
            }
            let result = processor::process_file(analysis, base_dir, backup_dir)
                .map_err(|e| (analysis.path.clone(), Error::from(e)));
            progress.on_file_done(
                done.fetch_add(1, Ordering::Relaxed) + 1,
                analyses.len(),
                &analysis.path,
            );
            Some(result)
        })
        .collect();

    let mut outcome = ApplyOutcome {
        cancelled: cancel.is_cancelled(),
        ..Default::default()
    };
    for result in results.into_iter().flatten() {
        match result {
            Ok(()) => outcome.processed += 1,
            Err(f) => outcome.failures.push(f),
        }
    }
    outcome
}

/// The files in `analyses` whose gain cannot be written, checked the way the
/// apply will check it (issue #134).
///
/// Call it on the selected set before the run so a read-only library is
/// reported up front rather than one failure at a time after the work, and
/// so those files are not backed up for a rewrite that cannot happen.
pub fn unwritable(analyses: &[AudioAnalysis]) -> Vec<PathBuf> {
    analyses
        .par_iter()
        .filter(|a| !is_writable(&a.path))
        .map(|a| a.path.clone())
        .collect()
}

/// Keep the analyses that need a gain change, or none when `lossless` is off.
pub fn select_processable(analyses: &[AudioAnalysis], lossless: bool) -> Vec<AudioAnalysis> {
    if !lossless {
        return Vec::new();
    }
    analyses
        .iter()
        .filter(|a| a.needs_gain())
        .cloned()
        .collect()
}

/// Deepest directory containing every file, used as the backup root.
pub fn common_base_dir(files: &[PathBuf]) -> Option<PathBuf> {
    let mut iter = files
        .iter()
        .filter_map(|f| f.parent().map(Path::to_path_buf));
    let first = iter.next()?;
    Some(iter.fold(first, |acc, p| common_prefix(&acc, &p)))
}

fn common_prefix(a: &Path, b: &Path) -> PathBuf {
    a.components()
        .zip(b.components())
        .take_while(|(x, y)| x == y)
        .map(|(x, _)| x)
        .collect()
}
