use anyhow::{Context, Result};
use baken_core::headroom::{
    self, AnalysisSummary, ApplyOutcome, AudioAnalysis, GainMode, TpTargetMode,
};
use clap::Parser;
use console::{style, Style};
use dialoguer::{theme::ColorfulTheme, Confirm};
use std::collections::HashSet;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::args::{Cli, Command, HeadroomArgs};
use crate::progress::with_bar;
use crate::report;
use crate::updater;

/// Files a headroom run could not analyze or could not write.
static FAILED: AtomicUsize = AtomicUsize::new(0);

pub fn run() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::Rbsort(args) => crate::rbsort::run(&args),
        Command::Cdjsafe(args) => crate::cdjsafe::run(&args),
        #[cfg(feature = "expressport")]
        Command::Expressport(args) => crate::expressport::run(&args),
        Command::Headroom(args) => run_headroom(&args),
    }
}

fn run_headroom(args: &HeadroomArgs) -> Result<()> {
    args.check().map_err(anyhow::Error::msg)?;
    // The guided mode asks questions; without a terminal it would analyse
    // everything and then fail at the first one.
    if !args.is_non_interactive() && !std::io::stdin().is_terminal() {
        anyhow::bail!(
            "baken headroom without arguments asks questions and needs a terminal. \
             Pass a path to run without prompts, or --analyze-only to only measure."
        );
    }
    print_banner();

    // Runs in the background during analysis; the notification is printed
    // last so the network call never delays startup (issue #46).
    let update_check = (!args.no_update_check).then(updater::spawn_check);

    let tp_mode = args.tp_mode();
    let gain_mode = args.gain_mode();
    print_tp_target_banner(tp_mode, gain_mode);

    let result = if args.is_non_interactive() {
        run_scriptable(args, tp_mode, gain_mode)
    } else {
        run_interactive(tp_mode, gain_mode)
    };
    // After everything is printed, so a script sees a failed file in the
    // exit code as well (issue #320).
    let result = result.and_then(|()| match FAILED.load(Ordering::Relaxed) {
        0 => Ok(()),
        1 => anyhow::bail!("1 file failed"),
        n => anyhow::bail!("{n} files failed"),
    });

    if let Some(handle) = update_check {
        updater::notify(handle);
    }

    result
}

fn print_tp_target_banner(tp_mode: TpTargetMode, gain_mode: GainMode) {
    match tp_mode {
        TpTargetMode::Uniform(t) => {
            println!(
                "{} TP target: {} dBTP (uniform delivery ceiling, AES TD1008 §7B)",
                style("▸").cyan(),
                style(format!("{:+.1}", t)).bold(),
            );
        }
        TpTargetMode::SplitBitrate(high, low) => {
            println!(
                "{} TP target: {} dBTP for ≥256 kbps, {} dBTP for <256 kbps (legacy split)",
                style("▸").cyan(),
                style(format!("{:+.1}", high)).bold(),
                style(format!("{:+.1}", low)).bold(),
            );
        }
    }
    let mode_text = match gain_mode {
        GainMode::Normalize => "normalize (raise quiet files, lower loud ones)",
        GainMode::BoostOnly => "boost only (files above the ceiling are skipped)",
    };
    println!("{} Gain mode: {}", style("▸").cyan(), mode_text);
}

/// Shared pipeline head: empty-check → analyze → summary gate → report table.
/// Returns None when there is nothing to process (message already printed).
fn analyze_and_report(
    files: &[PathBuf],
    tp_mode: TpTargetMode,
    gain_mode: GainMode,
) -> Result<Option<(Vec<AudioAnalysis>, AnalysisSummary)>> {
    if files.is_empty() {
        println!("\n{} No audio files found", style("⚠").yellow());
        println!(
            "  Supported formats: {}",
            headroom::supported_extensions().join(", ")
        );
        return Ok(None);
    }

    println!(
        "\n{} Found {} audio files",
        style("✓").green(),
        style(files.len()).cyan()
    );

    let all_analyses = analyze_files(files, tp_mode, gain_mode)?;
    let summary = AnalysisSummary::from_analyses(&all_analyses);

    if all_analyses.is_empty() && FAILED.load(Ordering::Relaxed) > 0 {
        println!("\n{} No file could be analyzed.", style("⚠").yellow());
        return Ok(None);
    }
    if !summary.has_processable() {
        println!("\n{} No files need a gain change.", style("ℹ").blue());
        let detail = match (FAILED.load(Ordering::Relaxed), gain_mode) {
            (1.., _) => "That is of the files that could be analyzed; see the warnings above.",
            (0, GainMode::Normalize) => "All files are already at the target ceiling.",
            (0, GainMode::BoostOnly) => "All files are already at or above the target ceiling.",
        };
        println!("  {}", detail);
        return Ok(None);
    }

    report::print_analysis_report(&all_analyses);
    Ok(Some((all_analyses, summary)))
}

fn write_csv_report(
    analyses: &[AudioAnalysis],
    base_dir: &Path,
    explicit_path: Option<&Path>,
) -> Result<()> {
    let rows: Vec<_> = analyses
        .iter()
        .filter(|a| a.needs_gain() || a.damage.is_some())
        .collect();
    let csv_path = headroom::generate_csv(&rows, base_dir, explicit_path)?;
    println!(
        "{} Report saved: {}",
        style("✓").green(),
        csv_path.display()
    );
    Ok(())
}

fn run_interactive(tp_mode: TpTargetMode, gain_mode: GainMode) -> Result<()> {
    let target_dir = std::env::current_dir().context("Failed to get current directory")?;

    println!(
        "{} Target directory: {}",
        style("▸").cyan(),
        style(target_dir.display()).bold()
    );

    let files = headroom::scan_audio_files(&target_dir);
    let Some((all_analyses, summary)) = analyze_and_report(&files, tp_mode, gain_mode)? else {
        return Ok(());
    };

    write_csv_report(&all_analyses, &target_dir, None)?;

    if summary.total_lossless() > 0 && !prompt_lossless_processing(&summary)? {
        println!("Done. No files were modified.");
        return Ok(());
    }

    let files_to_process = drop_without_ffmpeg(drop_unwritable(headroom::select_processable(
        &all_analyses,
        true,
    )));
    if files_to_process.is_empty() {
        println!("{} No files to process.", style("ℹ").blue());
        return Ok(());
    }

    let create_backup = Confirm::with_theme(&ColorfulTheme::default())
        .with_prompt("Create backup before processing?")
        .default(true)
        .interact()?;

    let backup_dir = if create_backup {
        let dir = headroom::create_backup_dir(&target_dir)?;
        println!("{} Backup directory: {}", style("✓").green(), dir.display());
        Some(dir)
    } else {
        None
    };

    let outcome = process_files(&files_to_process, &target_dir, backup_dir.as_deref());
    print_final_summary(&files_to_process, &outcome);
    Ok(())
}

fn run_scriptable(cli: &HeadroomArgs, tp_mode: TpTargetMode, gain_mode: GainMode) -> Result<()> {
    let (files, base_dir) = if cli.paths.is_empty() {
        let cwd = std::env::current_dir().context("Failed to get current directory")?;
        (headroom::scan_audio_files(&cwd), cwd)
    } else {
        let files = headroom::resolve_inputs(&cli.paths)?;
        let base = headroom::common_base_dir(&files)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        (files, base)
    };

    let Some((all_analyses, _)) = analyze_and_report(&files, tp_mode, gain_mode)? else {
        return Ok(());
    };

    if cli.report_enabled() {
        let explicit_path = cli
            .report
            .as_ref()
            .filter(|p| !p.as_os_str().is_empty())
            .map(PathBuf::as_path);
        write_csv_report(&all_analyses, &base_dir, explicit_path)?;
    }

    if cli.analyze_only {
        println!(
            "{} Analyze-only mode; no files modified.",
            style("ℹ").blue()
        );
        return Ok(());
    }

    let files_to_process = drop_without_ffmpeg(drop_unwritable(headroom::select_processable(
        &all_analyses,
        cli.lossless_enabled(),
    )));
    if files_to_process.is_empty() {
        println!(
            "{} No files to process with current flags.",
            style("ℹ").blue()
        );
        return Ok(());
    }

    let backup_dir = if let Some(path) = &cli.backup {
        let dir = if path.as_os_str().is_empty() {
            headroom::create_backup_dir(&base_dir)?
        } else {
            headroom::ensure_backup_dir(path)?
        };
        println!("{} Backup directory: {}", style("✓").green(), dir.display());
        Some(dir)
    } else {
        None
    };

    let outcome = process_files(&files_to_process, &base_dir, backup_dir.as_deref());
    print_final_summary(&files_to_process, &outcome);
    Ok(())
}

/// The count and the breakdown both describe what actually landed. Reporting
/// the plan instead meant a run where every file failed still ended on a
/// green tick claiming success (issue #132).
fn print_final_summary(attempted: &[AudioAnalysis], outcome: &ApplyOutcome) {
    let failed: HashSet<&Path> = outcome.failures.iter().map(|(p, _)| p.as_path()).collect();
    let processed: Vec<AudioAnalysis> = attempted
        .iter()
        .filter(|a| !failed.contains(a.path.as_path()))
        .cloned()
        .collect();

    if failed.is_empty() {
        println!(
            "\n{} Done! {} files processed.",
            style("✓").green().bold(),
            processed.len()
        );
    } else {
        println!(
            "\n{} Done! {} of {} files processed, {} failed (see the warnings above).",
            style("⚠").yellow().bold(),
            processed.len(),
            attempted.len(),
            failed.len()
        );
    }

    let summary = AnalysisSummary::from_analyses(&processed);
    report::print_counts(&[
        (summary.lossless_count, "lossless files"),
        (summary.mp3_lossless_count, "MP3 files (native, lossless)"),
        (
            summary.aac_lossless_count,
            "AAC/M4A files (native, lossless)",
        ),
    ]);
}

fn prompt_lossless_processing(summary: &AnalysisSummary) -> Result<bool> {
    let mut prompt_parts = Vec::new();

    if summary.lossless_count > 0 {
        prompt_parts.push(format!("{} lossless", summary.lossless_count));
    }
    if summary.mp3_lossless_count > 0 {
        prompt_parts.push(format!(
            "{} MP3 (lossless gain)",
            summary.mp3_lossless_count
        ));
    }
    if summary.aac_lossless_count > 0 {
        prompt_parts.push(format!(
            "{} AAC/M4A (lossless gain)",
            summary.aac_lossless_count
        ));
    }

    let prompt = format!(
        "Apply lossless gain adjustment to {} files?",
        prompt_parts.join(" + ")
    );

    Confirm::with_theme(&ColorfulTheme::default())
        .with_prompt(&prompt)
        .default(false)
        .interact()
        .map_err(Into::into)
}

fn print_banner() {
    let banner_style = Style::new().cyan().bold();
    let title = format!("baken v{}", env!("CARGO_PKG_VERSION"));
    println!();
    println!(
        "{}",
        banner_style.apply_to("╭─────────────────────────────────────╮")
    );
    println!("{}", banner_style.apply_to(format!("│{:^37}│", title)));
    println!(
        "{}",
        banner_style.apply_to(format!("│{:^37}│", "Bake'n Deck — CDJ Prep Toolkit"))
    );
    println!(
        "{}",
        banner_style.apply_to("╰─────────────────────────────────────╯")
    );
    println!();
}

fn analyze_files(
    files: &[PathBuf],
    tp_mode: TpTargetMode,
    gain_mode: GainMode,
) -> Result<Vec<AudioAnalysis>> {
    let outcome = with_bar(files.len(), "Analyzing...", |p, c| {
        headroom::analyze(files, tp_mode, gain_mode, p, c)
    })?;

    FAILED.fetch_add(outcome.failures.len(), Ordering::Relaxed);
    for (path, e) in &outcome.failures {
        // `{:#}` and not `{}`: baken_core::Error is transparent over anyhow,
        // so plain Display stops at the outermost context and drops the cause
        // that tells the user what to fix (issue #133).
        println!(
            "{} Failed to analyze {}: {:#}",
            style("⚠").yellow(),
            path.display(),
            e
        );
    }

    println!(
        "{} Analyzed {} files",
        style("✓").green(),
        outcome.analyses.len()
    );

    print_he_aac(&outcome.he_aac);
    print_damaged(&outcome.analyses);
    Ok(outcome.analyses)
}

/// HE-AAC is skipped, not failed (issue #268): nothing is wrong with the
/// file, its gain just cannot be changed without re-encoding.
fn print_he_aac(files: &[PathBuf]) {
    if files.is_empty() {
        return;
    }
    println!(
        "\n{} {} HE-AAC {} skipped: native gain cannot reach the SBR high band, and baken never re-encodes.",
        style("ℹ").blue(),
        files.len(),
        if files.len() == 1 { "file" } else { "files" }
    );
    for path in files {
        println!("  {} {}", style("•").dim(), path.display());
    }
}

/// Damaged files get no gain (issue #223); say which and why, since the same
/// damage may play as a burst of noise on a player.
fn print_damaged(analyses: &[AudioAnalysis]) {
    let damaged: Vec<_> = analyses
        .iter()
        .filter_map(|a| a.damage.map(|d| (a, d)))
        .collect();
    if damaged.is_empty() {
        return;
    }
    println!(
        "\n{} {} {} damaged and left alone:",
        style("⚠").yellow(),
        damaged.len(),
        if damaged.len() == 1 {
            "file looks"
        } else {
            "files look"
        }
    );
    for (a, damage) in damaged {
        println!(
            "  {} {}: {} (measured {:+.1} LUFS, {:+.1} dBTP)",
            style("•").dim(),
            a.path.display(),
            damage,
            a.input_i,
            a.input_tp
        );
    }
}

/// Name the files whose gain cannot be written and leave them out, before
/// the run rather than one failure at a time after it (issue #134). They are
/// dropped rather than attempted so a read-only library does not also fill a
/// backup folder with originals that were never going to change.
fn drop_unwritable(files: Vec<AudioAnalysis>) -> Vec<AudioAnalysis> {
    let blocked: HashSet<PathBuf> = headroom::unwritable(&files).into_iter().collect();
    if blocked.is_empty() {
        return files;
    }

    println!(
        "\n{} {} of {} files are read-only and cannot be rewritten; skipping them:",
        style("⚠").yellow(),
        blocked.len(),
        files.len()
    );
    let mut names: Vec<&PathBuf> = blocked.iter().collect();
    names.sort();
    for path in names.iter().take(10) {
        println!("  {} {}", style("•").dim(), path.display());
    }
    if names.len() > 10 {
        println!("  {} and {} more", style("•").dim(), names.len() - 10);
    }

    files
        .into_iter()
        .filter(|a| !blocked.contains(&a.path))
        .collect()
}

/// ffmpeg is optional: only compressed WAV and the odd Apple Lossless file
/// (more than one track, more than two channels) still need it for their
/// gain (issue #410). Without a working ffmpeg those files are named and left
/// out before anything is backed up, and count as failed in the exit code.
fn drop_without_ffmpeg(files: Vec<AudioAnalysis>) -> Vec<AudioAnalysis> {
    let needing: Vec<&Path> = files
        .iter()
        .filter(|a| headroom::gains_with_ffmpeg(a))
        .map(|a| a.path.as_path())
        .collect();
    if needing.is_empty() {
        return files;
    }
    let Err(e) = baken_core::check_ffmpeg() else {
        return files;
    };

    println!(
        "\n{} {} files (compressed WAV, or Apple Lossless with more than one track or two channels) need ffmpeg for their gain; skipping them:",
        style("⚠").yellow(),
        needing.len()
    );
    println!("  {}", style(e).dim());
    for path in needing.iter().take(10) {
        println!("  {} {}", style("•").dim(), path.display());
    }
    if needing.len() > 10 {
        println!("  {} and {} more", style("•").dim(), needing.len() - 10);
    }
    FAILED.fetch_add(needing.len(), Ordering::Relaxed);
    files
        .into_iter()
        .filter(|a| !headroom::gains_with_ffmpeg(a))
        .collect()
}

fn process_files(
    analyses: &[AudioAnalysis],
    base_dir: &Path,
    backup_dir: Option<&Path>,
) -> ApplyOutcome {
    let outcome = with_bar(analyses.len(), "Processing...", |p, c| {
        headroom::apply(analyses, base_dir, backup_dir, p, c)
    });

    FAILED.fetch_add(outcome.failures.len(), Ordering::Relaxed);
    for (path, e) in &outcome.failures {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        println!("{} {}: {:#}", style("⚠").yellow(), name, e);
    }

    outcome
}
