//! CLI wrapper for `baken expressport` (direct USB export, beta from 3.5.0 to 4.2.1).

use anyhow::Result;
use baken_export::settings::{CustomImage, CUSTOM_IMAGE};
use baken_export::volume::FileSystem;
use baken_export::{export, plan, Options, Plan, Report, Root};
use console::style;

use crate::args::ExpressportArgs;
use crate::progress::with_bar;
use crate::report::{print_counts, print_damaged};

pub fn run(args: &ExpressportArgs) -> Result<()> {
    if args.cdjsafe {
        baken_core::cdjsafe::check_encoder()?;
    }
    let opts = Options {
        xml: args.xml.clone(),
        device: args.device.clone(),
        playlists: args.playlist.clone(),
        anlz_roots: args.anlz_dir.clone(),
        settings_dir: args.settings_dir.clone(),
        no_settings: args.no_settings,
        device_name: args.device_name.clone(),
        cdjsafe: args.cdjsafe,
        generate_analysis: args.generate_analysis,
        prune: args.prune,
        onelibrary: args.onelibrary,
        artwork: args.artwork,
        my_tags: args.my_tags.clone(),
        browse: args.browse.clone(),
    };
    let plan = plan(&opts)?;
    print_plan(&plan);
    if args.dry_run {
        println!("{} Dry run; nothing written.", style("ℹ").blue());
        return Ok(());
    }

    let report = with_bar(plan.tracks.len(), "Exporting...", |p, c| {
        export(&plan, p, c)
    })?;
    print_report(&plan, &report);
    // After the summary, so a script sees the failure in the exit code too.
    match (report.failures.len(), report.unfinished.len()) {
        (0, 0) => Ok(()),
        (0, _) => anyhow::bail!("the library is written, but not everything after it was done"),
        (1, _) => anyhow::bail!("1 track failed and is not on the stick"),
        (n, _) => anyhow::bail!("{n} tracks failed and are not on the stick"),
    }
}

fn print_plan(plan: &Plan) {
    println!(
        "{} Device: {} (name {})",
        style("▸").cyan(),
        style(plan.device.display()).bold(),
        style(&plan.device_name).bold()
    );
    if !plan.volume_root {
        println!(
            "{} {} is not the root of a mounted volume. If the stick is not mounted there, this writes to your own disk; a player only reads a library at the root of a stick.",
            style("⚠").yellow(),
            plan.device.display()
        );
    }
    for w in plan.format_warnings() {
        println!("{} {w}", style("⚠").yellow());
    }
    if rekordbox_running() == Some(true) {
        println!(
            "{} rekordbox is running. It rewrites a device library on any stick it can see, so an export it reads or changes at the same time can end up half one library and half the other. Quit rekordbox, or eject the stick in rekordbox, before exporting.",
            style("⚠").yellow()
        );
    }
    let hfs = matches!(
        plan.filesystem,
        Some(FileSystem::HfsPlus | FileSystem::HfsPlusCaseSensitive)
    );
    let library_note = match (plan.root, plan.moves_library, hfs) {
        (Root::Hidden, true, _) => Some(
            "Library folder: PIONEER becomes .PIONEER, hidden, before anything is written. On an HFS+ stick rekordbox writes .PIONEER, and a CDJ-3000 does not find a library under PIONEER (Cmd-Shift-. shows .PIONEER in Finder)",
        ),
        (Root::Hidden, false, true) => Some(
            "Library folder: .PIONEER, hidden, as rekordbox writes it on an HFS+ stick (Cmd-Shift-. shows it in Finder)",
        ),
        (Root::Hidden, false, false) => {
            Some("Library folder: .PIONEER, hidden, where this stick's library already is")
        }
        (Root::Pioneer, ..) => None,
    };
    if let Some(note) = library_note {
        println!("{} {note}", style("▸").cyan());
    }
    if let Some(h) = &plan.player_history {
        let lists = if h.lists.is_empty() {
            String::new()
        } else {
            format!(" ({})", h.lists.join(", "))
        };
        let import =
            "To keep them, connect the stick to rekordbox and import the history there first.";
        if h.dropped >= h.entries {
            println!(
                "{} The stick holds play history a player recorded{lists}, {} plays, all of tracks this export does not put on the stick, so the new library cannot carry it. {import}",
                style("⚠").yellow(),
                h.entries
            );
        } else {
            println!(
                "{} Play history a player recorded on the stick{lists}, {} plays: carried over into the new library, so rekordbox can still import it.",
                style("▸").cyan(),
                h.entries
            );
            if h.dropped > 0 {
                println!(
                    "{} {} of those plays are of tracks this export does not put on the stick, and they are left out. {import}",
                    style("⚠").yellow(),
                    h.dropped
                );
            }
        }
    }
    if plan.onelibrary_unreadable {
        println!(
            "{} The stick's exportLibrary.db could not be read. If a OneLibrary player recorded play history there, this export loses it: connect the stick to rekordbox and import the history first.",
            style("⚠").yellow()
        );
    }
    let replaced = plan
        .browse
        .as_ref()
        .map(|b| b.replaces())
        .unwrap_or_default();
    let mut kept = plan.preferences.changed();
    kept.retain(|what| !replaced.contains(what));
    if !kept.is_empty() {
        println!(
            "{} Kept from the stick's export.pdb: {} (set in rekordbox, not in the XML)",
            style("▸").cyan(),
            kept.join(", ")
        );
    }
    if !plan.preferences_unreadable.is_empty() {
        println!(
            "{} The stick's export.pdb holds its {} in a form baken does not read, so the export writes rekordbox's defaults there.",
            style("⚠").yellow(),
            plan.preferences_unreadable.join(", ")
        );
    }
    // an exportExt.pdb on the stick is replaced by ours, not removed
    let onelibrary: Vec<&str> = plan
        .onelibrary_files
        .iter()
        .copied()
        .filter(|&f| plan.my_tags.is_none() || f != baken_export::EXT_FILE)
        .collect();
    if plan.onelibrary {
        if !onelibrary.is_empty() {
            println!(
                "{} This stick carries rekordbox's OneLibrary ({}): it is replaced after export.pdb is written.",
                style("▸").cyan(),
                onelibrary.join(", ")
            );
        }
    } else if onelibrary.contains(&"exportLibrary.db") {
        println!(
            "{} This stick also carries rekordbox's OneLibrary ({}). Without --onelibrary expressport writes the Device Library only, so writing export.pdb removes them. OneLibrary players (CDJ-3000X, XDJ-AZ, OPUS-QUAD, OMNIS-DUO) will then show \"OneLibrary not found\" instead of rekordbox's old library, until rekordbox 7.3 or later builds one from the new export.pdb when the stick is connected to it. --onelibrary writes one now.",
            style("⚠").yellow(),
            onelibrary.join(", ")
        );
    } else if !onelibrary.is_empty() {
        println!(
            "{} This stick also carries part of a rekordbox export that expressport does not write ({}), so writing export.pdb removes it.",
            style("⚠").yellow(),
            onelibrary.join(", ")
        );
    }
    println!(
        "{} Playlists: {}",
        style("▸").cyan(),
        plan.playlist_names().join(", ")
    );
    let indexed = if plan.anlz_roots.is_empty() {
        "no rekordbox analysis directory".to_string()
    } else {
        format!(
            "{} analysis files indexed under {}",
            plan.anlz_files_indexed,
            plan.anlz_roots
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    println!(
        "{} Tracks: {} ({indexed})",
        style("▸").cyan(),
        style(plan.tracks.len()).cyan()
    );
    match plan.space_available {
        Some(free) => println!(
            "{} Space: up to {} to write, {} free",
            style("▸").cyan(),
            size(plan.space_needed),
            size(free)
        ),
        None => println!(
            "{} Space: up to {} to write (free space unknown, not checked)",
            style("▸").cyan(),
            size(plan.space_needed)
        ),
    }
    match &plan.settings_dir {
        Some(dir) => {
            let missing: Vec<&str> = baken_export::settings::OPTIONAL
                .into_iter()
                .filter(|f| {
                    !plan.settings_files.contains(f)
                        && plan.settings_kept.iter().all(|k| k.file != *f)
                })
                .collect();
            let note = match missing.as_slice() {
                [] => String::new(),
                [f] => format!(" (without {f}, which is optional)"),
                _ => format!(" (without {}, which are optional)", missing.join(" and ")),
            };
            println!(
                "{} My Settings from {}{note}",
                style("▸").cyan(),
                dir.display()
            );
            if !plan.settings_kept.is_empty() {
                let kept: Vec<String> = plan
                    .settings_kept
                    .iter()
                    .map(|k| format!("{} ({} {})", k.file, k.model, k.version))
                    .collect();
                println!(
                    "{} Kept as a player saved them on the stick: {}",
                    style("▸").cyan(),
                    kept.join(", ")
                );
            }
            match &plan.custom_image {
                CustomImage::Copy(_) => println!(
                    "{} Custom jog image: {} into the stick's root",
                    style("▸").cyan(),
                    CUSTOM_IMAGE
                ),
                CustomImage::Missing => println!(
                    "{} DEVSETTING.DAT asks for a custom jog image, but {} has no {CUSTOM_IMAGE}: the stick gets the setting without the picture",
                    style("⚠").yellow(),
                    dir.display()
                ),
                CustomImage::Off => {}
            }
        }
        None => println!(
            "{} No My Settings: the player keeps its own",
            style("▸").cyan()
        ),
    }
    if plan.onelibrary {
        println!(
            "{} OneLibrary: exportLibrary.db is written too, for the CDJ-3000X, XDJ-AZ, OPUS-QUAD and OMNIS-DUO",
            style("▸").cyan()
        );
    }
    if plan.artwork {
        println!(
            "{} Artwork: the picture embedded in each audio file, as 80 and 240 pixel thumbnails",
            style("▸").cyan()
        );
    }
    if let Some(browse) = &plan.browse {
        for (what, list) in [
            ("Categories", browse.categories()),
            ("Sort keys", browse.sort()),
        ] {
            if let Some(list) = list {
                println!(
                    "{} {what} on the player: {} (the rest hidden)",
                    style("▸").cyan(),
                    list.join(", ")
                );
            }
        }
    }
    if let Some(tags) = &plan.my_tags {
        let tagged = tags.tagged(plan.tracks.iter().map(|t| t.device.track.id));
        println!(
            "{} My Tags: {} tags in the columns {}; {tagged} of the {} tracks carry some",
            style("▸").cyan(),
            tags.tag_count(),
            tags.columns().join(", "),
            plan.tracks.len()
        );
        if tagged == 0 {
            println!(
                "{} None of the tracks to export has My Tags in the file. Its track keys must be the XML's TrackIDs.",
                style("⚠").yellow()
            );
        }
    }
    if plan.cdjsafe {
        println!(
            "{} CDJ-safe mode: every track becomes 320 kbps CBR MP3",
            style("▸").cyan()
        );
    }
    if plan.generated() > 0 {
        println!(
            "{} {} tracks have no rekordbox analysis: waveforms will be computed from the audio (no phrase data)",
            style("▸").cyan(),
            plan.generated()
        );
    }
    if plan.without_grid() > 0 {
        println!(
            "{} {} of them have no beat grid in the XML (no TEMPO): the player shows their BPM only after detecting it while playing, and quantize and beat sync cannot use them",
            style("⚠").yellow(),
            plan.without_grid()
        );
    }
    let stale: Vec<&str> = plan
        .stale_seek_tables()
        .map(|t| t.device.track.name.as_str())
        .collect();
    if !stale.is_empty() {
        println!(
            "{} {} FLAC files changed after rekordbox analysed them (a headroom run re-encodes FLAC), so the seek table in their analysis points into the old file. The export rebuilds it from each file. Before a USB export from rekordbox itself, analyse them again in rekordbox:",
            style("⚠").yellow(),
            stale.len()
        );
        print_names(&stale);
    }
    let offline: Vec<&str> = plan
        .offline()
        .map(|t| t.device.track.name.as_str())
        .collect();
    if !offline.is_empty() {
        println!(
            "{} {} tracks whose source file is not there (a drive not connected?) stay on the stick as an earlier export left them:",
            style("▸").cyan(),
            offline.len()
        );
        print_names(&offline);
    }
    if plan.active_loops() > 0 {
        println!(
            "{} {} tracks get an active loop (a memory loop named {})",
            style("▸").cyan(),
            plan.active_loops(),
            baken_export::collection::ACTIVE_LOOP_MARKER
        );
    }
    for w in plan.active_loop_warnings() {
        println!("{} {w}", style("⚠").yellow());
    }
    if plan.coloured_memory_cues() > 0 {
        println!(
            "{} {} memory cues get a colour from their name (as in [red] Drop)",
            style("▸").cyan(),
            plan.coloured_memory_cues()
        );
    }
    for s in &plan.skipped {
        println!("{} Skipped {}: {}", style("⚠").yellow(), s.name, s.reason);
    }
}

fn print_report(plan: &Plan, r: &Report) {
    if r.cancelled {
        println!(
            "{} Cancelled; export.pdb was not written.",
            style("⚠").yellow()
        );
        return;
    }
    for f in &r.failures {
        println!("{} {}: {}", style("⚠").yellow(), f.name, f.message);
    }
    if r.prune_skipped {
        let why = match (r.failures.len(), r.sources_missing) {
            (0, m) => format!("{m} tracks have no source file"),
            (f, 0) => format!("{f} tracks failed"),
            (f, m) => format!("{f} tracks failed and {m} have no source file"),
        };
        println!(
            "{} --prune skipped because {why}: their files from an earlier export stay on the stick until a run where every track is reachable and succeeds.",
            style("⚠").yellow(),
        );
    }
    if let Some(e) = &r.onelibrary_error {
        println!(
            "{} OneLibrary could not be written ({e}), so the stick carries export.pdb only: OneLibrary players will show \"OneLibrary not found\".",
            style("⚠").yellow()
        );
    }
    if let Some(e) = &r.my_tags_error {
        println!(
            "{} My Tags could not be written ({e}), so the stick carries none.",
            style("⚠").yellow()
        );
    }
    if r.onelibrary_kept > 0 {
        println!(
            "{} {} of rekordbox's old library files could not be removed. Delete what is left of {} in {}, so that the stick carries one library.",
            style("⚠").yellow(),
            r.onelibrary_kept,
            baken_export::ONELIBRARY_FILES.join(", "),
            plan.device.join(plan.root.name()).join("rekordbox").display()
        );
    }
    if !r.unfinished.is_empty() {
        println!(
            "{} The library is on the stick, but this could not be done after it was written:",
            style("⚠").yellow()
        );
        for what in &r.unfinished {
            println!("  {} {what}", style("•").dim());
        }
    }
    println!(
        "\n{} Done! {} tracks in the device library.",
        style("✓").green().bold(),
        r.tracks_in_database
    );
    print_counts(&[
        (r.copied, "audio files copied"),
        (r.transcoded, "audio files transcoded"),
        (r.kept, "audio files already on the stick"),
        (r.anlz_files, "analysis files written"),
        (r.anlz_unchanged, "analysis files already up to date"),
        (
            r.anlz_generated,
            "tracks with analysis computed from the audio",
        ),
        (
            r.seek_tables_rebuilt,
            "FLAC seek tables rebuilt from the file",
        ),
        (
            r.seek_tables_dropped,
            "FLAC seek tables left out: the file's frames could not all be read",
        ),
        (r.artwork, "tracks with artwork"),
        (
            r.history_plays,
            "plays of the player's history carried over",
        ),
        (
            r.history_dropped,
            "plays of the player's history left out (their tracks are not on the stick)",
        ),
        (r.pruned, "stale files removed"),
        (
            r.onelibrary_removed,
            "files of rekordbox's old library removed",
        ),
        (
            r.apple_double_kept,
            "._ files the system did not let baken remove",
        ),
        (r.failures.len(), "tracks failed (left out of the database)"),
    ]);
    let library = plan.device.join(plan.root.name());
    println!(
        "  {} {}",
        style("•").dim(),
        library.join("rekordbox/export.pdb").display()
    );
    for (written, file) in [
        (r.my_tags_written, baken_export::EXT_FILE),
        (r.onelibrary_written, baken_export::onelibrary::FILE),
    ] {
        if written {
            println!(
                "  {} {}",
                style("•").dim(),
                library.join("rekordbox").join(file).display()
            );
        }
    }
    if !plan.settings_files.is_empty() {
        println!(
            "  {} {} settings files in {}",
            style("•").dim(),
            plan.settings_files.len(),
            library.display()
        );
    }
    if r.custom_image_written {
        println!(
            "  {} {}",
            style("•").dim(),
            plan.device.join(CUSTOM_IMAGE).display()
        );
    }
    print_damaged(&r.damaged);
}

/// Whether the rekordbox app is running (issue #292): rekordbox 7.2.14 for
/// Windows rewrote a stick's databases within a minute of seeing it. Its
/// agent does not count. `pgrep` on macOS (the bundle's executable is
/// `rekordbox`), `tasklist` on Windows; `None` where that cannot be asked.
/// A warning only: the DJ may have ejected the stick in rekordbox already.
fn rekordbox_running() -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("pgrep")
            .args(["-x", "rekordbox"])
            .stdout(std::process::Stdio::null())
            .status()
            .ok()?;
        // 0: found, 1: none, anything else: pgrep failed
        match status.code() {
            Some(0) => Some(true),
            Some(1) => Some(false),
            _ => None,
        }
    }
    #[cfg(windows)]
    {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq rekordbox.exe", "/NH"])
            .output()
            .ok()?;
        out.status.success().then(|| {
            String::from_utf8_lossy(&out.stdout)
                .to_ascii_lowercase()
                .contains("rekordbox.exe")
        })
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        None
    }
}

/// Up to ten names, one per line, and how many more there are.
fn print_names(names: &[&str]) {
    for name in names.iter().take(10) {
        println!("  {} {name}", style("•").dim());
    }
    if names.len() > 10 {
        println!("  {} and {} more", style("•").dim(), names.len() - 10);
    }
}

/// Bytes in decimal megabytes or gigabytes, as Finder shows them.
fn size(bytes: u64) -> String {
    match bytes as f64 {
        b if b >= 1e9 => format!("{:.1} GB", b / 1e9),
        b => format!("{:.1} MB", b / 1e6),
    }
}
