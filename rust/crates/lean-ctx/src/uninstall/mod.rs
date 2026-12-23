// SPDX-License-Identifier: Apache-2.0

/// Something uninstall could not remove or clean: one plain line on
/// stderr (the CLI logs only errors), and counted so the summary never
/// claims a clean removal.
macro_rules! leftover {
    ($($arg:tt)*) => {
        $crate::uninstall::report_leftover(&format!($($arg)*))
    };
}

mod agents;
mod binary;
mod parsers;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use lean_ctx::core::pathutil::safe_canonicalize_or_self;

use agents::{
    remove_hook_files, remove_mcp_configs, remove_plan_mode_settings, remove_project_agent_files,
    remove_rules_files, remove_shell_hook,
};

pub(super) fn backup_before_modify(path: &Path, dry_run: bool) {
    if dry_run {
        return;
    }
    if path.exists() {
        // GHSA-x992-2945-crwx: a cloned repository can ship
        // `<file>.lean-ctx.bak` as a symlink; never write the backup through it.
        let bak = bak_path_for(path);
        if let Ok(bytes) = fs::read(path) {
            let _ = lean_ctx::config_io::write_backup_nofollow(path, &bak, &bytes);
        }
    }
}

/// What this run left in place (see [`leftover!`]).
static LEFTOVERS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn report_leftover(message: &str) {
    LEFTOVERS.fetch_add(1, Ordering::Relaxed);
    eprintln!("  ! {message}");
}

pub fn bak_path_for(path: &Path) -> PathBuf {
    let filename = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!("{filename}.lean-ctx.bak"))
}

fn cleanup_bak(path: &Path) {
    let bak = bak_path_for(path);
    if bak.exists() {
        let _ = fs::remove_file(&bak);
    }
}

pub(super) fn shorten(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rel) => format!("~/{}", rel.display()),
        Err(_) => path.display().to_string(),
    }
}

pub(super) fn copilot_instructions_path(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        return home.join("Library/Application Support/Code/User/github-copilot-instructions.md");
    }
    #[cfg(target_os = "linux")]
    {
        let user_dirs = [
            home.join(".config/Code/User"),
            home.join(".config/Code - Insiders/User"),
            home.join(".vscode-server/data/User"),
        ];
        let user_dir = user_dirs
            .iter()
            .find(|p| p.exists())
            .cloned()
            .unwrap_or_else(|| user_dirs[0].clone());
        return user_dir.join("github-copilot-instructions.md");
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("Code/User/github-copilot-instructions.md");
        }
    }
    #[allow(unreachable_code)]
    home.join(".config/Code/User/github-copilot-instructions.md")
}

/// Write `content`, made from the text `base` the caller read, to `path` only
/// if not in dry-run mode: atomically, so an interrupted uninstall never leaves
/// half a config, and with the permission bits the file has. Refused when the
/// file no longer holds `base`.
pub(super) fn safe_write(
    path: &Path,
    base: &str,
    content: &str,
    dry_run: bool,
) -> Result<(), String> {
    if dry_run {
        return Ok(());
    }
    lean_ctx::config_io::write_edited_without_backup(path, Some(base), content, true)?;
    // If we successfully wrote the cleaned file, the backup is no longer needed.
    cleanup_bak(path);
    Ok(())
}

/// Rewrite a rules file only if not in dry-run mode: atomically (temp file +
/// rename), owner-only, and through a symlink only when it stays within
/// `$HOME` — the writer setup uses. The caller already took the
/// `.lean-ctx.bak` copy, which goes once the write succeeded.
pub(super) fn safe_write_rules(
    path: &Path,
    base: &str,
    content: &str,
    dry_run: bool,
) -> Result<(), String> {
    if dry_run {
        return Ok(());
    }
    lean_ctx::config_io::write_edited_without_backup(path, Some(base), content, false)?;
    cleanup_bak(path);
    Ok(())
}

/// Remove `path` only if not in dry-run mode.
pub(super) fn safe_remove(path: &Path, dry_run: bool) -> Result<(), std::io::Error> {
    if dry_run {
        return Ok(());
    }
    fs::remove_file(path)?;
    // If we successfully removed the file, also remove its backup.
    cleanup_bak(path);
    Ok(())
}

// ---------------------------------------------------------------------------
// Help
// ---------------------------------------------------------------------------

/// Print usage for `lean-ctx uninstall`.
///
/// This MUST stay side-effect free: `lean-ctx uninstall --help` previously fell
/// through to [`run`] and removed everything, so help is now short-circuited in
/// the CLI dispatch before any removal happens.
pub fn print_help() {
    println!(
        "\
lean-ctx uninstall — remove lean-ctx cleanly

USAGE:
    lean-ctx uninstall [OPTIONS]

OPTIONS:
    --dry-run        Preview every change without modifying anything
    --keep-config    Preserve MCP configs and rules (for a later reinstall)
    --keep-binary    Leave the lean-ctx binary in place
    -h, --help       Show this help and exit (does NOT uninstall)

WHAT IT REMOVES:
    • Running processes (daemon, proxy) and autostart entries
    • Shell hooks and proxy environment from your shell rc files
    • MCP server configs and rules from every detected AI tool/IDE
    • Skill directories and project integration files
    • The data directory and the lean-ctx binary

    The copies of your own config files in config-backups/ (in the data
    directory) stay. Delete them yourself when you no longer need them.

EXAMPLES:
    lean-ctx uninstall --dry-run     # see exactly what would change
    lean-ctx uninstall               # full clean removal"
    );
}

/// Options of `lean-ctx uninstall`: `(dry_run, keep_config, keep_binary)`.
///
/// Every argument must be a known flag. A typo such as `--dry-rnu` used to be
/// ignored and ran a full, irreversible uninstall; it is now an error.
pub fn parse_args(rest: &[String]) -> Result<(bool, bool, bool), String> {
    let (mut dry_run, mut keep_config, mut keep_binary) = (false, false, false);
    for arg in rest {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            "--keep-config" => keep_config = true,
            "--keep-binary" => keep_binary = true,
            other => {
                return Err(format!(
                    "lean-ctx uninstall: unknown argument '{other}'; nothing was removed.\n\
                     Usage: lean-ctx uninstall [--dry-run] [--keep-config] [--keep-binary] \
                     (see: lean-ctx uninstall --help)"
                ));
            }
        }
    }
    Ok((dry_run, keep_config, keep_binary))
}

// ---------------------------------------------------------------------------
// Main entry
// ---------------------------------------------------------------------------

/// Returns whether the uninstall finished: `false` when items were left
/// (or the home directory is unknown), so the command exits non-zero.
#[must_use]
pub fn run(dry_run: bool, keep_config: bool, keep_binary: bool) -> bool {
    let Some(home) = dirs::home_dir() else {
        eprintln!(
            "lean-ctx uninstall: could not determine the home directory; nothing was removed."
        );
        return false;
    };
    LEFTOVERS.store(0, Ordering::Relaxed);

    let mode_label = if keep_config {
        "uninstall --keep-config"
    } else {
        "uninstall"
    };

    if dry_run {
        println!("\n  lean-ctx {mode_label} --dry-run\n  ──────────────────────────────────\n");
        println!("  Preview mode — no files will be modified.\n");
    } else {
        println!("\n  lean-ctx {mode_label}\n  ──────────────────────────────────\n");
    }

    if keep_config {
        println!("  Mode: keep-config (MCP configs and rules preserved for reinstall)\n");
    }

    // Stop everything first so nothing respawns or holds the files/data we remove next.
    binary::stop_processes(dry_run);

    let mut removed_any = false;

    removed_any |= remove_shell_hook(&home, dry_run);
    if dry_run {
        crate::proxy_setup::preview_proxy_cleanup(&home);
    } else {
        crate::proxy_setup::uninstall_proxy_env(&home, false);
    }

    if keep_config {
        println!("  · Skipped: MCP configs (--keep-config)");
        println!("  · Skipped: Rules files (--keep-config)");
    } else {
        removed_any |= remove_mcp_configs(&home, dry_run);
        removed_any |= remove_rules_files(&home, dry_run);
        if !dry_run {
            try_claude_mcp_remove();
        }
    }

    removed_any |= remove_hook_files(&home, dry_run);
    removed_any |= remove_plan_mode_settings(&home, dry_run);
    removed_any |= remove_skill_dirs(&home, dry_run);
    removed_any |= remove_project_agent_files(dry_run);

    if dry_run {
        println!("  Would remove proxy autostart (LaunchAgent/systemd)");
        println!("  Would remove daemon autostart (LaunchAgent/systemd)");
        println!("  Would remove auto-update schedule (LaunchAgent/systemd/Task)");
    } else {
        lean_ctx::proxy_autostart::uninstall(true);
        lean_ctx::daemon_autostart::uninstall(true);
        // The 6-hourly self-update agent (com.leanctx.autoupdate) is a *separate*
        // autostart entry from daemon/proxy. Without this it survives uninstall and
        // keeps relaunching the now-deleted binary every 6h. remove_schedule() is the
        // same idempotent routine used elsewhere (macOS/Linux/Windows aware).
        // Another instance's schedule (the default install's) is left
        // alone on purpose: not a leftover of this uninstall.
        let had_schedule = lean_ctx::core::update_scheduler::schedule_status().enabled;
        match lean_ctx::core::update_scheduler::remove_schedule() {
            Ok(()) if had_schedule => {
                println!("  ✓ Auto-update schedule removed");
                removed_any = true;
            }
            Ok(()) => {}
            Err(_) if !lean_ctx::daemon_autostart::controls_user_services() => {
                println!(
                    "  · Auto-update schedule: {}",
                    lean_ctx::daemon_autostart::not_this_instance_message()
                );
            }
            Err(e) => leftover!("Failed to remove auto-update schedule: {e}"),
        }
    }

    if !dry_run {
        cleanup_bak_files(&home);
    }

    removed_any |= remove_data_dir(&home, dry_run);

    // Last filesystem step: every file-removal pass above has run, so
    // installer-created directories that are empty now stay empty.
    if !dry_run {
        sweep_empty_installer_dirs(&home);
    }

    // Remove the binary itself last: once it's gone we can't re-exec, and on Unix the
    // running process keeps working until exit.
    removed_any |= binary::remove_binaries(&home, dry_run, keep_binary);

    println!();

    let leftovers = LEFTOVERS.swap(0, Ordering::Relaxed);
    for line in summary_lines(removed_any, leftovers, dry_run, keep_config, mode_label) {
        println!("{line}");
    }
    finished(leftovers, dry_run)
}

/// A preview always finishes; a real run only when nothing was left.
fn finished(leftovers: usize, dry_run: bool) -> bool {
    dry_run || leftovers == 0
}

/// The closing block. Any leftover (a file it could not clean or remove)
/// replaces the success words: uninstall never claims a clean removal it
/// did not do.
fn summary_lines(
    removed_any: bool,
    leftovers: usize,
    dry_run: bool,
    keep_config: bool,
    mode_label: &str,
) -> Vec<String> {
    let rule = "  ──────────────────────────────────".to_string();
    if !dry_run && leftovers > 0 {
        let what = if leftovers == 1 { "item" } else { "items" };
        return vec![
            rule,
            format!(
                "  lean-ctx was NOT fully removed: {leftovers} {what} could not be cleaned (listed above).\n  \
                 Fix them (permissions, open files) and run `lean-ctx {mode_label}` again.\n"
            ),
        ];
    }
    if !removed_any {
        return vec!["  Nothing to remove — lean-ctx was not configured.\n".into()];
    }
    let done = if dry_run {
        format!(
            "  The above changes WOULD be applied.\n  Run `lean-ctx {mode_label}` to execute.\n"
        )
    } else if keep_config {
        "  Runtime data removed. MCP configs preserved for reinstall.\n  \
         Reinstall with: cargo install lean-ctx\n"
            .into()
    } else {
        "  lean-ctx fully removed. Restart your shell to drop stale aliases.\n  \
         Verify with: command -v lean-ctx   # should print nothing\n"
            .into()
    };
    vec![rule, done]
}

// ---------------------------------------------------------------------------
// Marked block removal (for AGENTS.md, SharedMarkdown)
// ---------------------------------------------------------------------------

/// Remove every complete block between the `start` and `end` marker lines
/// ([`lean_ctx::marked_block::block_span`]). Markers count only as whole
/// lines (GL #1158): a marker quoted inside user prose is user text, and a
/// block without its end line stays.
pub(super) fn remove_marked_block(content: &str, start: &str, end: &str) -> String {
    match lean_ctx::marked_block::block_span(content, start, end) {
        Some((si, after_end)) => {
            let before = &content[..si];
            let after = &content[after_end..];
            let mut out = String::new();
            // `\r` too: in a CRLF file a `\n`-only trim stops at the `\r`,
            // and every install/uninstall cycle would add blank lines.
            out.push_str(before.trim_end_matches(['\r', '\n']));
            out.push('\n');
            // The rest on its own: joined first, a start line above the block
            // could pair with an end line below it and take the user's text.
            let after = remove_marked_block(after, start, end);
            if !after.trim().is_empty() {
                out.push('\n');
                out.push_str(after.trim_start_matches(['\r', '\n']));
            }
            out
        }
        _ => content.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Skill directories: lean-ctx SKILL.md + scripts
// ---------------------------------------------------------------------------

fn remove_skill_dirs(home: &Path, dry_run: bool) -> bool {
    let claude_state = lean_ctx::core::editor_registry::claude_state_dir(home);
    let codebuddy_state = lean_ctx::core::editor_registry::codebuddy_state_dir(home);
    let mut skill_dirs: Vec<(&str, PathBuf)> = vec![
        ("Claude Code", claude_state.join("skills/lean-ctx")),
        ("CodeBuddy", codebuddy_state.join("skills/lean-ctx")),
        ("Cursor", home.join(".cursor/skills/lean-ctx")),
        (
            "Codex CLI",
            lean_ctx::core::home::resolve_codex_dir()
                .unwrap_or_else(|| home.join(".codex"))
                .join("skills/lean-ctx"),
        ),
        ("Grok", home.join(".grok/skills/lean-ctx")),
        ("Copilot", home.join(".copilot/skills/lean-ctx")),
        ("OpenClaw", home.join(".openclaw/skills/lean-ctx")),
    ];

    // If CLAUDE_CONFIG_DIR differs from ~/.claude, also clean default path
    let default_claude_skill = home.join(".claude/skills/lean-ctx");
    if !skill_dirs.iter().any(|(_, p)| *p == default_claude_skill) {
        skill_dirs.push(("Claude Code (default)", default_claude_skill));
    }

    // If CODEBUDDY_CONFIG_DIR differs from ~/.codebuddy, also clean default path
    let default_codebuddy_skill = home.join(".codebuddy/skills/lean-ctx");
    if !skill_dirs
        .iter()
        .any(|(_, p)| *p == default_codebuddy_skill)
    {
        skill_dirs.push(("CodeBuddy (default)", default_codebuddy_skill));
    }

    let mut removed = false;
    for (name, dir) in &skill_dirs {
        if !dir.exists() {
            continue;
        }
        if dry_run {
            println!("  Would remove {name} skill directory");
            removed = true;
        } else if let Err(e) = fs::remove_dir_all(dir) {
            leftover!("Failed to remove {name} skill dir: {e}");
        } else {
            println!("  ✓ {name} skill directory removed");
            removed = true;
        }
    }
    removed
}

// ---------------------------------------------------------------------------
// Data directory
// ---------------------------------------------------------------------------

/// Every lean-ctx directory an uninstall must delete, de-duplicated and
/// order-preserving.
///
/// Historically this used `dirs::data_dir()` / `dirs::data_local_dir()`, which on
/// macOS both resolve to `~/Library/Application Support` — so the *real* runtime
/// dirs (`~/.local/share`, `~/.local/state`, `~/.cache`) were never removed and a
/// "full" uninstall left >150 MB of data + cache behind. We now resolve through the
/// exact same [`core::paths`](lean_ctx::core::paths) functions the daemon/proxy use,
/// so every XDG category (config/data/state/cache, honoring `LEAN_CTX_*_DIR` and
/// `XDG_*` overrides) is covered, plus the legacy single-dir and macOS
/// Application Support locations for older installs.
fn data_dirs_to_remove(home: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![home.join(".lean-ctx"), home.join(".config/lean-ctx")];

    let push = |dirs: &mut Vec<PathBuf>, p: PathBuf| {
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    };

    // Canonical XDG categories actually written at runtime.
    for resolved in [
        lean_ctx::core::paths::config_dir(),
        lean_ctx::core::paths::data_dir(),
        lean_ctx::core::paths::state_dir(),
        lean_ctx::core::paths::cache_dir(),
    ]
    .into_iter()
    .flatten()
    {
        push(&mut dirs, resolved);
    }

    // Older installs (and Windows %LOCALAPPDATA%) may have used the platform dir.
    for platform_dir in [dirs::data_local_dir(), dirs::data_dir()]
        .into_iter()
        .flatten()
    {
        push(&mut dirs, platform_dir.join("lean-ctx"));
    }

    dirs
}

fn remove_data_dir(home: &Path, dry_run: bool) -> bool {
    let mut removed = false;

    let dirs_to_remove = data_dirs_to_remove(home);
    let backups = config_backups_in(&dirs_to_remove);
    for dir in &backups {
        println!(
            "  · Backups of your config files {} in {}; delete it yourself when you no longer need it",
            if dry_run { "would stay" } else { "stay" },
            shorten(dir, home)
        );
    }

    for data_dir in &dirs_to_remove {
        if !data_dir.exists() {
            continue;
        }
        let short = shorten(data_dir, home);
        let what = if data_dir.is_symlink() {
            "link to a data directory"
        } else {
            "data directory"
        };
        if dry_run {
            println!("  Would remove {what} ({short})");
            removed = true;
            continue;
        }
        match remove_dir_except(data_dir, &backups) {
            Ok(true) => {
                println!("  ✓ Removed {what} ({short})");
                removed = true;
            }
            Ok(false) => {}
            Err(e) => leftover!("Failed to remove {short}: {e}"),
        }
    }

    // Project-local .lean-ctx/ and .lean-ctx-id in CWD
    if let Ok(cwd) = std::env::current_dir() {
        let project_dir = cwd.join(".lean-ctx");
        let project_id = cwd.join(".lean-ctx-id");
        for p in [&project_dir, &project_id] {
            if p.exists() {
                if dry_run {
                    println!("  Would remove {}", p.display());
                    removed = true;
                } else if p.is_dir() {
                    // Run in the home directory this is the data directory.
                    if remove_dir_except(p, &backups).is_ok_and(|removed| removed) {
                        println!("  ✓ Removed {}", p.display());
                        removed = true;
                    }
                } else if fs::remove_file(p).is_ok() {
                    println!("  ✓ Removed {}", p.display());
                    removed = true;
                }
            }
        }
    }

    if !removed {
        println!("  · No data directory found");
    }
    removed
}

/// The non-empty config backup directories of `data_dirs`. They hold the only
/// copies of the user's own files from before lean-ctx edited them. Resolved,
/// because the same directory can have two names (`/home` → `/var/home`).
fn config_backups_in(data_dirs: &[PathBuf]) -> Vec<PathBuf> {
    data_dirs
        .iter()
        .map(|dir| safe_canonicalize_or_self(dir).join(lean_ctx::config_io::BACKUP_DIR))
        .filter(|backups| match fs::read_dir(backups) {
            Ok(mut entries) => entries.next().is_some(),
            // An unreadable directory counts as one that holds backups.
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Remove `dir`, but nothing in the directories `keep` (resolved, as from
/// [`config_backups_in`]), which may lie anywhere below it. A link goes itself,
/// never what it points to. Returns whether anything was removed.
fn remove_dir_except(dir: &Path, keep: &[PathBuf]) -> std::io::Result<bool> {
    if dir.is_symlink() {
        remove_link(dir)?;
        return Ok(true);
    }
    remove_resolved_dir_except(&safe_canonicalize_or_self(dir), keep)
}

/// Remove a file or a link. Windows wants `remove_dir` for a link to a directory.
fn remove_link(path: &Path) -> std::io::Result<()> {
    fs::remove_file(path).or_else(|e| {
        if cfg!(windows) && path.is_symlink() {
            fs::remove_dir(path)
        } else {
            Err(e)
        }
    })
}

fn remove_resolved_dir_except(dir: &Path, keep: &[PathBuf]) -> std::io::Result<bool> {
    if !keep.iter().any(|kept| kept.starts_with(dir)) {
        fs::remove_dir_all(dir)?;
        return Ok(true);
    }
    let mut removed = false;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if keep.contains(&path) {
            continue;
        }
        // Not `Path::is_dir`: a link goes itself, never what it points to.
        if entry.file_type()?.is_dir() {
            removed |= remove_resolved_dir_except(&path, keep)?;
        } else {
            remove_link(&path)?;
            removed = true;
        }
    }
    Ok(removed)
}

fn try_claude_mcp_remove() {
    let result = std::process::Command::new("claude")
        .args(["mcp", "remove", "lean-ctx", "--scope", "user"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    match result {
        Ok(s) if s.success() => println!("  ✓ Removed lean-ctx from Claude MCP registry"),
        _ => {} // claude CLI not available or already removed
    }
}

// ---------------------------------------------------------------------------
// .bak cleanup: remove orphaned backup files after successful surgical removal
// ---------------------------------------------------------------------------

/// Every directory the installer may have written backups or files into:
/// agent config roots, their well-known subdirectories, and the project-local
/// config dirs in CWD.
fn scan_dirs(home: &Path) -> Vec<PathBuf> {
    let base_dirs: Vec<PathBuf> = vec![
        home.join(".cursor"),
        home.join(".claude"),
        lean_ctx::core::editor_registry::claude_state_dir(home),
        home.join(".codebuddy"),
        lean_ctx::core::editor_registry::codebuddy_state_dir(home),
        lean_ctx::core::editor_registry::zed_config_dir(home),
        home.join(".gemini"),
        home.join(".gemini/antigravity"),
        home.join(".gemini/antigravity-cli"),
        lean_ctx::core::home::resolve_codex_dir().unwrap_or_else(|| home.join(".codex")),
        home.join(".codeium"),
        home.join(".codeium/windsurf"),
        home.join(".config/opencode"),
        home.join(".config/amp"),
        home.join(".config/crush"),
        home.join(".config/zed"),
        home.join(".qwen"),
        home.join(".trae"),
        home.join(".codewhale"),
        home.join(".deepseek"),
        lean_ctx::core::editor_registry::muse_config_dir(home),
        home.join(".aws/amazonq"),
        home.join(".kiro"),
        home.join(".kiro/settings"),
        home.join(".ampcoder"),
        home.join(".pi"),
        home.join(".pi/agent"),
        home.join(".hermes"),
        home.join(".grok"),
        home.join(".verdent"),
        home.join(".cline"),
        home.join(".roo"),
        home.join(".continue"),
        home.join(".jb-rules"),
        home.join(".openclaw"),
        home.join(".augment"),
        home.join(".qoder"),
        home.join(".qoderwork"),
        home.join(".aider"),
        home.join(".emacs.d"),
        home.join(".copilot"),
        home.join(".github"),
        home.join(".config/mcphub"),
        home.join(".config/sublime-text"),
    ];

    // Installers write into well-known subdirectories (hook scripts, rules
    // files, steering docs, …). read_dir below is non-recursive, so backups in
    // those subdirectories were previously missed (GL #558).
    const KNOWN_SUBDIRS: [&str; 6] = ["hooks", "rules", "skills", "steering", "settings", "User"];
    let mut dirs_to_scan: Vec<PathBuf> = Vec::with_capacity(base_dirs.len() * 4);
    for dir in base_dirs {
        for sub in KNOWN_SUBDIRS {
            let p = dir.join(sub);
            if p.is_dir() {
                dirs_to_scan.push(p);
            }
        }
        dirs_to_scan.push(dir);
    }

    // Project-local config dirs in CWD get the same backup treatment as HOME:
    // setup writes (and uninstall removes) rules/hooks there too.
    if let Ok(cwd) = std::env::current_dir() {
        for rel in [
            ".cursor/rules",
            ".claude",
            ".claude/rules",
            ".claude/hooks",
            ".codebuddy",
            ".codebuddy/rules",
            ".codebuddy/hooks",
            ".kiro/steering",
            ".github",
            ".github/hooks",
            ".vscode",
        ] {
            let p = cwd.join(rel);
            if p.is_dir() {
                dirs_to_scan.push(p);
            }
        }
    }

    dirs_to_scan
}

/// Removes the backups in `dir` that only lean-ctx names, returns how many, and
/// adds the ones that may be the user's own to `left`.
fn clean_backups_in(dir: &Path, left: &mut std::collections::BTreeSet<PathBuf>) -> usize {
    let mut cleaned = 0;
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.ends_with(".lean-ctx.tmp") {
            let _ = fs::remove_file(entry.path());
            cleaned += 1;
            continue;
        }
        // Backups of our own hook scripts / rules files
        // (lean-ctx-rewrite.sh.bak, lean-ctx.mdc.bak, …): the originals
        // are lean-ctx-owned and already removed at this point, so the
        // backups are pure leftovers.
        if name_str.ends_with(".bak")
            && (name_str.starts_with("lean-ctx-") || name_str.starts_with("lean-ctx."))
        {
            let _ = fs::remove_file(entry.path());
            cleaned += 1;
            continue;
        }
        if name_str.contains(".lean-ctx.invalid.") && name_str.ends_with(".bak") {
            let _ = fs::remove_file(entry.path());
            cleaned += 1;
            continue;
        }
        if name_str.ends_with(".lean-ctx.bak") {
            let original_name = name_str.trim_end_matches(".lean-ctx.bak");
            let original = entry.path().with_file_name(original_name);
            if original.exists() {
                match fs::read_to_string(&original) {
                    Ok(c) if !c.contains("lean-ctx") => {
                        let _ = fs::remove_file(entry.path());
                        cleaned += 1;
                    }
                    _ => {}
                }
            } else {
                let _ = fs::remove_file(entry.path());
                cleaned += 1;
            }
            continue;
        }
        // A plain .bak file that mentions lean-ctx: a backup by an
        // older version, or the user's own copy. Nothing tells them
        // apart, so it is named and stays.
        if name_str.ends_with(".bak")
            && !name_str.contains(".lean-ctx")
            && let Ok(bak_content) = fs::read_to_string(entry.path())
            && bak_content.contains("lean-ctx")
        {
            left.insert(entry.path());
        }
    }
    cleaned
}

fn cleanup_bak_files(home: &Path) {
    let dirs_to_scan = scan_dirs(home);
    let mut cleaned = 0;
    let mut left = std::collections::BTreeSet::new();
    for dir in &dirs_to_scan {
        cleaned += clean_backups_in(dir, &mut left);
    }

    // Also clean shell RC backups
    let rc_baks = [
        home.join(".zshrc.lean-ctx.bak"),
        home.join(".zshenv.lean-ctx.bak"),
        home.join(".bashrc.lean-ctx.bak"),
        home.join(".bashenv.lean-ctx.bak"),
    ];
    for bak in &rc_baks {
        if bak.exists() {
            let original_name = bak
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .trim_end_matches(".lean-ctx.bak")
                .to_string();
            let original = bak.with_file_name(original_name);
            if original.exists() {
                if let Ok(c) = fs::read_to_string(&original)
                    && !c.contains("lean-ctx")
                {
                    let _ = fs::remove_file(bak);
                    cleaned += 1;
                }
            } else {
                let _ = fs::remove_file(bak);
                cleaned += 1;
            }
        }
    }

    if cleaned > 0 {
        println!("  ✓ Cleaned up {cleaned} backup file(s)");
    }
    if !left.is_empty() {
        println!("  · Left in place, may be your own copies; delete them yourself if not:");
        for path in left {
            println!("      {}", shorten(&path, home));
        }
    }
}

/// Sweep now-empty installer-created directories (hooks/, rules/, skills/,
/// steering/). `fs::remove_dir` refuses to delete non-empty directories, so
/// anything still holding user content survives untouched. Runs as the last
/// filesystem step of `run()` — after every file-removal pass has finished.
fn sweep_empty_installer_dirs(home: &Path) {
    let mut swept = 0;
    for dir in scan_dirs(home) {
        let is_installer_dir = dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| matches!(n, "hooks" | "rules" | "skills" | "steering"));
        if is_installer_dir && fs::remove_dir(&dir).is_ok() {
            swept += 1;
        }
    }
    if swept > 0 {
        println!("  ✓ Removed {swept} empty installer director(y/ies)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    /// MR !569 review: the CLI logs only errors, so a file uninstall could
    /// not clean is a plain line and the summary never claims success.
    #[test]
    fn uninstall_with_leftovers_does_not_claim_a_full_removal() {
        let clean = summary_lines(true, 0, false, false, "uninstall").join("\n");
        assert!(clean.contains("lean-ctx fully removed"));
        let left = summary_lines(true, 2, false, false, "uninstall").join("\n");
        assert!(!left.contains("lean-ctx fully removed"), "{left}");
        assert!(left.contains("NOT fully removed: 2 items"), "{left}");
        let kept = summary_lines(true, 1, false, true, "uninstall --keep-config").join("\n");
        assert!(!kept.contains("Runtime data removed"), "{kept}");
        assert!(kept.contains("1 item could not"), "{kept}");
        // Nothing removed but something left: still not "nothing to remove".
        let none = summary_lines(false, 1, false, false, "uninstall").join("\n");
        assert!(!none.contains("Nothing to remove"), "{none}");
        // The uninstall sources report failures through `leftover!`, not
        // through a WARN log record the CLI level hides.
        for (name, source) in [
            ("agents.rs", include_str!("agents.rs").replace("\r\n", "\n")),
            ("binary.rs", include_str!("binary.rs").replace("\r\n", "\n")),
            (
                "shell_init.rs",
                include_str!("../cli/shell_init.rs").replace("\r\n", "\n"),
            ),
        ] {
            assert!(!source.contains("tracing::warn!"), "{name}");
        }
        // Items left: the command exits non-zero after the summary.
        assert!(finished(0, false));
        assert!(!finished(2, false));
        assert!(finished(2, true));
        let dispatch = include_str!("../cli/dispatch/mod.rs").replace("\r\n", "\n");
        assert!(
            dispatch.contains("if !uninstall::run(dry_run, keep_config, keep_binary) {\n                            std::process::exit(1);"),
            "uninstall exits 0 with items left"
        );
        let before = LEFTOVERS.load(Ordering::Relaxed);
        report_leftover("test leftover");
        assert!(LEFTOVERS.load(Ordering::Relaxed) > before);
    }

    #[test]
    fn parse_args_accepts_known_flags_and_rejects_typos() {
        assert_eq!(parse_args(&[]), Ok((false, false, false)));
        assert_eq!(
            parse_args(&args(&["--keep-binary", "--dry-run", "--keep-config"])),
            Ok((true, true, true))
        );
        for bad in ["--dry-rnu", "--keep", "yes", "-y"] {
            let err = parse_args(&args(&["--dry-run", bad])).unwrap_err();
            assert!(err.contains(&format!("'{bad}'")), "{err}");
            assert!(err.contains("nothing was removed"), "{err}");
            assert!(err.contains("lean-ctx uninstall --help"), "{err}");
        }
    }

    #[test]
    fn remove_rules_files_cleans_loaded_and_legacy_pi_antigravity_codex_rules() {
        let _lock = lean_ctx::core::data_dir::test_env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let _pi = lean_ctx::test_env::EnvVarGuard::set(
            "PI_CODING_AGENT_DIR",
            home.join("custom-pi").to_string_lossy().as_ref(),
        );
        let _codex = lean_ctx::test_env::EnvVarGuard::set(
            "CODEX_HOME",
            home.join(".codex").to_string_lossy().as_ref(),
        );
        let block = format!(
            "{}\nrules\n{}\n",
            lean_ctx::core::rules_canonical::START_MARK,
            lean_ctx::core::rules_canonical::END_MARK
        );
        let write = |rel: &str, body: &str| {
            let path = home.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        // Setup ran with the default Pi dir; uninstall sees the override too.
        write(".pi/agent/AGENTS.md", &format!("# Mine\n\n{block}"));
        write("custom-pi/AGENTS.md", &block);
        write(".gemini/AGENTS.md", &block);
        write(
            ".gemini/config/rules/lean-ctx.md",
            &format!("---\ntrigger: always_on\n---\n\n{block}"),
        );
        write(".codex/instructions.md", &block);
        write(".pi/rules/lean-ctx.md", &format!("lean-ctx\n{block}"));
        write(
            ".gemini/antigravity/rules/lean-ctx.md",
            &format!("lean-ctx\n{block}"),
        );

        assert!(remove_rules_files(home, false));

        let pi = std::fs::read_to_string(home.join(".pi/agent/AGENTS.md")).unwrap();
        assert_eq!(pi.trim(), "# Mine", "Pi user content survives: {pi}");
        for gone in [
            ".gemini/AGENTS.md",
            "custom-pi/AGENTS.md",
            ".gemini/config/rules/lean-ctx.md",
            ".codex/instructions.md",
            ".pi/rules/lean-ctx.md",
            ".gemini/antigravity/rules/lean-ctx.md",
        ] {
            assert!(!home.join(gone).exists(), "{gone} must be removed");
        }
    }

    /// Antigravity's `~/.gemini/AGENTS.md` only ever held a marked block, so
    /// a pre-v13 heading plus a quoted end marker in the user's own text is
    /// not a lean-ctx block and stays.
    #[test]
    fn marker_only_shared_file_ignores_heading_and_quoted_end_marker() {
        let _lock = lean_ctx::core::data_dir::test_env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let path = home.join(".gemini/AGENTS.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mine = format!(
            "# Context Engineering Layer\nMy notes on lean-ctx: its block ends with `{}`.\n\n## Keep\nthis\n",
            lean_ctx::core::rules_canonical::END_MARK
        );
        std::fs::write(&path, &mine).unwrap();

        remove_rules_files(home, false);

        assert_eq!(std::fs::read_to_string(&path).unwrap(), mine);
    }

    /// A shared file whose lean-ctx block lost its end line keeps every
    /// byte: the block's extent is unknown, and the user's text after the
    /// start marker would otherwise go together with the backup.
    #[test]
    fn shared_file_with_unterminated_block_is_left_untouched() {
        let _lock = lean_ctx::core::data_dir::test_env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let _codex = lean_ctx::test_env::EnvVarGuard::set(
            "CODEX_HOME",
            home.join(".codex").to_string_lossy().as_ref(),
        );
        let path = home.join(".config/opencode/AGENTS.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mine = format!(
            "# Mine\nintro\n{}\nold rule\n\nMy own paragraph\nkeep me\n## My heading\ntail\n",
            lean_ctx::core::rules_canonical::START_MARK
        );
        std::fs::write(&path, &mine).unwrap();

        remove_rules_files(home, false);

        assert_eq!(std::fs::read_to_string(&path).unwrap(), mine);
    }

    /// Setup appends the shared block to a CRLF file; uninstall must give
    /// back the exact bytes, so repeated cycles do not grow blank lines.
    #[test]
    fn crlf_shared_file_install_uninstall_round_trip_is_byte_stable() {
        let _lock = lean_ctx::core::data_dir::test_env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let _codex = lean_ctx::test_env::EnvVarGuard::set(
            "CODEX_HOME",
            home.join(".codex").to_string_lossy().as_ref(),
        );
        let path = home.join(".config/opencode/AGENTS.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = "# Mine\r\nnotes\r\n\r\n## After\r\nkeep\r\n";
        let fresh = lean_ctx::rules_inject::rules_shared_content();
        std::fs::write(&path, original).unwrap();

        for _ in 0..2 {
            let current = std::fs::read_to_string(&path).unwrap();
            let installed =
                lean_ctx::core::rules_canonical::RulesFile::parse(&current).merged_with(&fresh);
            std::fs::write(&path, installed).unwrap();
            remove_rules_files(home, false);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }
    }

    /// A dedicated rules file is deleted only for the lean-ctx marker line;
    /// the user's notes beside the block survive, and a file that merely
    /// mentions lean-ctx is not ours.
    #[test]
    fn dedicated_rules_file_needs_the_marker_line_and_keeps_user_notes() {
        let _lock = lean_ctx::core::data_dir::test_env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let dir = home.join(".cline/rules");
        std::fs::create_dir_all(&dir).unwrap();
        let mention = dir.join("lean-ctx.md");
        std::fs::write(&mention, "# My lean-ctx cheat sheet\n").unwrap();
        let roo = home.join(".roo/rules/lean-ctx.md");
        std::fs::create_dir_all(roo.parent().unwrap()).unwrap();
        std::fs::write(
            &roo,
            format!(
                "# My notes\n\n{}\nrules\n{}\n",
                lean_ctx::core::rules_canonical::START_MARK,
                lean_ctx::core::rules_canonical::END_MARK
            ),
        )
        .unwrap();

        remove_rules_files(home, false);

        assert_eq!(
            std::fs::read_to_string(&mention).unwrap(),
            "# My lean-ctx cheat sheet\n"
        );
        assert_eq!(std::fs::read_to_string(&roo).unwrap(), "# My notes\n");
    }

    #[test]
    fn data_dirs_to_remove_covers_canonical_xdg_categories() {
        // `core::paths::*_dir()` reads the (test-sandboxed) data-dir env, which a
        // parallel `isolated_data_dir()` repoints under `test_env_lock`. We resolve
        // those dirs twice — once inside `data_dirs_to_remove` and once in the
        // assertion loop — so without the lock the value can flip between the two
        // reads (override active → dropped) and the set won't contain the second
        // value. Hold the lock so the env stays fixed across both reads (#991).
        let _lock = lean_ctx::core::data_dir::test_env_lock();
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/home/tester"));
        let dirs = data_dirs_to_remove(&home);

        // Legacy single-dir + pre-split config dir are always targeted.
        assert!(dirs.contains(&home.join(".lean-ctx")));
        assert!(dirs.contains(&home.join(".config/lean-ctx")));

        // Regression guard for the macOS data/state/cache leak (#uninstall-completeness):
        // the set MUST include whatever core::paths actually resolves for every XDG
        // category. The old dirs::data_dir()-based code missed these — on macOS they
        // collapse onto Application Support — leaving the real ~/.local/share +
        // ~/.local/state + ~/.cache (>150 MB) behind after a "full" uninstall.
        for resolved in [
            lean_ctx::core::paths::config_dir(),
            lean_ctx::core::paths::data_dir(),
            lean_ctx::core::paths::state_dir(),
            lean_ctx::core::paths::cache_dir(),
        ]
        .into_iter()
        .flatten()
        {
            assert!(
                dirs.contains(&resolved),
                "uninstall would NOT remove canonical dir: {}",
                resolved.display()
            );
        }

        // Each directory is listed exactly once (removed once, no churn).
        let mut seen = HashSet::new();
        for d in &dirs {
            assert!(seen.insert(d.clone()), "duplicate dir: {}", d.display());
        }
    }

    /// The only copies of the user's original files went with the data directory.
    #[test]
    fn removing_the_data_dir_keeps_the_config_backups() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("lean-ctx");
        let backup = data
            .join(lean_ctx::config_io::BACKUP_DIR)
            .join("a.original.bak");
        fs::create_dir_all(backup.parent().unwrap()).unwrap();
        fs::create_dir_all(data.join("sessions")).unwrap();
        fs::write(data.join("stats.json"), "{}").unwrap();
        fs::write(&backup, "user text").unwrap();

        let remove = |dir: &Path| {
            let keep = config_backups_in(std::slice::from_ref(&data));
            remove_dir_except(dir, &keep).unwrap()
        };
        // Also from a directory above, as with a data dir inside the config dir.
        assert!(remove(tmp.path()));
        assert_eq!(fs::read_to_string(&backup).unwrap(), "user text");
        assert_eq!(fs::read_dir(&data).unwrap().count(), 1);
        assert!(!remove(&data), "nothing left");

        // The same directory under another name, and a link to it.
        #[cfg(unix)]
        {
            let alias = tempfile::tempdir().unwrap();
            let home = alias.path().join("home");
            std::os::unix::fs::symlink(tmp.path(), &home).unwrap();
            assert!(!remove(&home.join("lean-ctx")));
            assert!(remove(&home), "the link itself");
            assert!(!home.is_symlink());
            assert_eq!(fs::read_to_string(&backup).unwrap(), "user text");
        }

        // Without backups the directory goes as a whole.
        fs::remove_file(&backup).unwrap();
        assert!(remove(&data));
        assert!(!data.exists());
    }

    /// Any `.bak` whose text names lean-ctx was deleted, the user's own too.
    #[test]
    fn a_bak_file_of_the_user_survives_the_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let theirs = tmp.path().join("settings.json.bak");
        let ours = tmp.path().join("settings.json.lean-ctx.bak");
        for path in [&theirs, &ours] {
            fs::write(path, "uses lean-ctx").unwrap();
        }

        let mut left = std::collections::BTreeSet::new();
        assert_eq!(clean_backups_in(tmp.path(), &mut left), 1);

        assert_eq!(left, [theirs.clone()].into());
        assert!(theirs.exists());
        assert!(!ours.exists());
    }

    /// #2175 review: the live config migration journal, an unfinished
    /// receipt update and the archived journals
    /// (`*.v4-migration.[original.]<sha16>.*`) all live beside the config, so
    /// uninstall removes them in the same pass as the config directory —
    /// archives are handled exactly like the live journal.
    #[test]
    fn config_migration_journals_and_archives_go_with_the_config_dir() {
        let _isolated = lean_ctx::core::data_dir::isolated_data_dir();
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/home/tester"));
        let config = lean_ctx::core::config::Config::path().expect("isolated config path");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(&config, "compression_level = \"standard\"\n").unwrap();
        let (backup, receipt) =
            lean_ctx::config_io::config_migration_journal_files(&config).unwrap();
        let next = lean_ctx::config_io::config_migration_next_receipt_file(&config).unwrap();
        let archive =
            backup.with_file_name("config.toml.v4-migration.original.0123456789abcdef.bak");
        let removed: Vec<PathBuf> = data_dirs_to_remove(&home)
            .iter()
            .filter_map(|dir| dir.canonicalize().ok())
            .collect();
        for file in [&backup, &receipt, &next, &archive] {
            let parent = file.parent().unwrap().canonicalize().unwrap();
            assert!(
                removed.iter().any(|dir| parent.starts_with(dir)),
                "uninstall would leave {} behind",
                file.display()
            );
        }
    }
}
