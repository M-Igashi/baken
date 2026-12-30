use baken_core::headroom::{AudioAnalysis, Damage, DecodeErrors, GainMethod, GAIN_STEP};
use console::{style, Style};

/// `• <count> <label>` for every count above zero.
pub fn print_counts(counts: &[(usize, &str)]) {
    for &(count, label) in counts {
        if count > 0 {
            println!("  {} {} {}", style("•").dim(), count, label);
        }
    }
}

/// Tracks whose audio did not decode in places, where the output is silent
/// (issue #467).
pub fn print_damaged(damaged: &[(String, DecodeErrors)]) {
    if damaged.is_empty() {
        return;
    }
    println!(
        "\n{} Damaged audio: silent where it does not decode, the rest is in time. Get a clean copy of these:",
        style("⚠").yellow()
    );
    for (name, errors) in damaged {
        let what = Damage::DecodeErrors(*errors);
        println!("  {} {name}: {what}", style("•").dim());
    }
}

pub fn print_analysis_report(analyses: &[AudioAnalysis]) {
    let header_style = Style::new().bold().cyan();
    let lossless_style = Style::new().green();
    let mp3_lossless_style = Style::new().yellow();
    let dim_style = Style::new().dim();

    // Calculate column width (use character count, not byte count)
    let filename_width = analyses
        .iter()
        .filter(|a| a.needs_gain())
        .map(|a| a.filename.chars().count())
        .max()
        .unwrap_or(8)
        .clamp(8, 40);

    println!();

    let mp3_label = format!("MP3 files (native lossless, {:.1} dB steps)", GAIN_STEP);
    let aac_label = format!("AAC/M4A files (native lossless, {:.1} dB steps)", GAIN_STEP);
    let sections: &[(GainMethod, &str, &Style)] = &[
        (
            GainMethod::FfmpegLossless,
            "lossless files (precise gain)",
            &lossless_style,
        ),
        (
            GainMethod::Mp3Lossless,
            mp3_label.as_str(),
            &mp3_lossless_style,
        ),
        (
            GainMethod::AacLossless,
            aac_label.as_str(),
            &mp3_lossless_style,
        ),
    ];

    let mut total = 0;
    for (method, label, accent_style) in sections {
        let files: Vec<_> = analyses
            .iter()
            .filter(|a| a.gain_method == *method)
            .collect();
        if !files.is_empty() {
            total += files.len();
            println!(
                "{} {} {}",
                accent_style.apply_to("●"),
                header_style.apply_to(format!("{}", files.len())),
                label,
            );
            print_file_table(&files, filename_width, accent_style);
            println!();
        }
    }

    if total == 0 {
        println!("{} No files need a gain change.", dim_style.apply_to("ℹ"));
    }
}

fn print_file_table(files: &[&AudioAnalysis], filename_width: usize, accent_style: &Style) {
    let dim_style = Style::new().dim();

    // Pad before styling: fmt width counts ANSI escape bytes, so applying a
    // width specifier to an already-styled value breaks column alignment.
    println!(
        "  {}",
        dim_style.apply_to(format!(
            "{:<width$} {:>8} {:>12} {:>10} {:>12}",
            "Filename",
            "LUFS",
            "True Peak",
            "Target",
            "Gain",
            width = filename_width,
        ))
    );

    for analysis in files {
        // Use character count instead of byte count to handle multi-byte UTF-8 characters
        let char_count = analysis.filename.chars().count();
        let display_name: String = if char_count > filename_width {
            let truncated: String = analysis.filename.chars().take(filename_width - 1).collect();
            format!("{}…", truncated)
        } else {
            analysis.filename.clone()
        };

        let gain_str = format!("{:>12}", format!("{:+.1} dB", analysis.effective_gain));
        let target_str = format!("{:>8.1}", analysis.target_tp);

        println!(
            "  {:<width$} {:>8.1} {:>10.1} dBTP {} dBTP {}",
            display_name,
            analysis.input_i,
            analysis.input_tp,
            dim_style.apply_to(target_str),
            accent_style.apply_to(gain_str),
            width = filename_width,
        );
    }
}
