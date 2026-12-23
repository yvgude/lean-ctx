// SPDX-License-Identifier: Apache-2.0

// `update` writes colour only to a terminal: piped or captured (CI, Docker,
// installers) it prints plain text (W3 finding 8, launch 09.12.2026).
macro_rules! say {
    () => {
        println!()
    };
    ($($arg:tt)*) => {
        println!(
            "{}",
            crate::core::theme::plain_unless_tty(
                format!($($arg)*),
                std::io::IsTerminal::is_terminal(&std::io::stdout()),
            )
        )
    };
}
macro_rules! say_inline {
    ($($arg:tt)*) => {
        print!(
            "{}",
            crate::core::theme::plain_unless_tty(
                format!($($arg)*),
                std::io::IsTerminal::is_terminal(&std::io::stdout()),
            )
        )
    };
}
macro_rules! say_err {
    ($($arg:tt)*) => {
        eprintln!(
            "{}",
            crate::core::theme::plain_unless_tty(
                format!($($arg)*),
                std::io::IsTerminal::is_terminal(&std::io::stderr()),
            )
        )
    };
}

use super::{
    AutoUpdateGate, CURRENT_VERSION, UpdateMode, acquire_update_lock, automatic_update_gate,
    constant_time_eq, download_bytes, execute_prepared_transaction, extract_binary, fetch_release,
    find_asset_url, gpu_build_already_installed, gpu_next_steps, gpu_platform_asset_name,
    load_update_receipt, looks_like_version, parse_target_version, platform_asset_name,
    post_update_rewire, prepare_update_transaction, print_rewire_plan, recover_pending_transaction,
    rollback_to_previous, sha256_hex, verify_download_integrity,
};

pub(super) fn run_with_mode(args: &[String], mode: UpdateMode, setup: &dyn super::SetupRefresh) {
    let mut check_only = args.iter().any(|a| a == "--check");
    let quiet = args.iter().any(|a| a == "--quiet");
    let skip_rules = args.iter().any(|a| a == "--skip-rules");
    let force = args.iter().any(|a| a == "--force");
    // The scheduler invokes `update --quiet --scheduled`. `--quiet` alone also
    // marks an automatic run for backward compatibility with schedulers that
    // were installed before `--scheduled` existed.
    let scheduled = args.iter().any(|a| a == "--scheduled");
    // `--dry-run`: report the release and the setup refresh; change nothing.
    let dry_run = args.iter().any(|a| a == "--dry-run");
    if dry_run {
        if let Some(flag) = args.iter().find(|a| {
            matches!(
                a.as_str(),
                "--schedule" | "--rollback" | "--pin" | "--unpin" | "--recover-update"
            )
        }) {
            say_err!("  \x1b[31m✗\x1b[0m `--dry-run` cannot be combined with `{flag}`.");
            std::process::exit(2);
        }
        check_only = true;
    }

    if args.iter().any(|a| a == "--insecure") {
        say_err!(
            "  \x1b[31m✗\x1b[0m `--insecure` is no longer supported; refusing an unverifiable update."
        );
        std::process::exit(2);
    }

    // The Windows deferred helper invokes the newly installed binary with this
    // private recovery flag. It must never perform a network update. The helper
    // holds the updater lock while it swaps files, so it passes the private
    // lock-held marker to avoid trying to acquire the same lock recursively.
    if args.iter().any(|a| a == "--recover-update") {
        let lock_held = args.iter().any(|a| a == "--lock-held");
        let _lock = if lock_held {
            None
        } else {
            match acquire_update_lock() {
                Ok(lock) => Some(lock),
                Err(e) => {
                    say_err!("  \x1b[31m✗\x1b[0m Cannot recover update state: {e}");
                    std::process::exit(1);
                }
            }
        };
        let current_exe = match std::env::current_exe() {
            Ok(path) => path,
            Err(e) => {
                say_err!("  \x1b[31m✗\x1b[0m Cannot locate current executable: {e}");
                std::process::exit(1);
            }
        };
        if let Err(e) = recover_pending_transaction(&current_exe) {
            say_err!("  \x1b[31m✗\x1b[0m Update recovery failed: {e}");
            std::process::exit(1);
        }
        return;
    }

    // Handle --schedule subcommand
    if let Some(pos) = args.iter().position(|a| a == "--schedule") {
        let sub = args.get(pos + 1).map_or("", String::as_str);
        match sub {
            "off" | "disable" => {
                if let Err(e) = crate::core::update_scheduler::remove_schedule() {
                    say_err!("  \x1b[31m✗\x1b[0m Failed to disable auto-updates: {e}");
                    std::process::exit(1);
                }
                if let Err(e) = crate::core::update_scheduler::set_auto_update(false, false, 6) {
                    say_err!(
                        "  \x1b[31m✗\x1b[0m The update schedule was removed, but the setting could not be saved: {e}"
                    );
                    std::process::exit(1);
                }
                say!("  \x1b[32m✓\x1b[0m Auto-updates disabled.");
                say!("  \x1b[2mRe-enable anytime: lean-ctx update --schedule\x1b[0m");
                return;
            }
            "status" => {
                let info = crate::core::update_scheduler::schedule_status();
                say!();
                say!("  {info}");
                say!();
                return;
            }
            "notify" => {
                let cfg = crate::core::config::Config::load();
                let hours = cfg.updates.check_interval_hours;
                match crate::core::update_scheduler::install_schedule(hours) {
                    Ok(info) => {
                        save_schedule_setting_or_exit(true, hours);
                        say!("  \x1b[32m✓\x1b[0m Update notifications enabled ({info})");
                        say!(
                            "  \x1b[2mYou'll be notified but updates won't install automatically.\x1b[0m"
                        );
                    }
                    Err(e) => {
                        say_err!("  \x1b[31m✗\x1b[0m {e}");
                        std::process::exit(1);
                    }
                }
                return;
            }
            _ => {
                let hours = if sub.is_empty() {
                    6
                } else {
                    sub.trim_end_matches('h')
                        .parse::<u64>()
                        .unwrap_or(6)
                        .clamp(1, 168)
                };
                match crate::core::update_scheduler::install_schedule(hours) {
                    Ok(info) => {
                        save_schedule_setting_or_exit(false, hours);
                        say!();
                        say!("  \x1b[32m✓\x1b[0m {info}");
                        say!("  \x1b[2mDisable anytime: lean-ctx update --schedule off\x1b[0m");
                        say!();
                    }
                    Err(e) => {
                        say_err!("  \x1b[31m✗\x1b[0m Failed to enable auto-updates: {e}");
                        std::process::exit(1);
                    }
                }
                return;
            }
        }
    }

    if args.iter().any(|a| a == "--status") {
        let pin = crate::core::config::Config::load_global()
            .updates
            .pinned_version
            .unwrap_or_else(|| "<latest>".to_string());
        say!("Pinned version: {pin}");
        match load_update_receipt() {
            Ok(Some(receipt)) => say!(
                "{}",
                serde_json::to_string_pretty(&receipt).unwrap_or_default()
            ),
            Ok(None) => say!("No update receipt is recorded."),
            Err(e) => {
                say_err!("  \x1b[31m✗\x1b[0m Cannot read update receipt: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    if args.iter().any(|a| a == "--rollback") {
        if let Err(e) = rollback_to_previous() {
            say_err!("  \x1b[31m✗\x1b[0m Rollback failed: {e}");
            std::process::exit(1);
        }
        say!("  \x1b[32m✓\x1b[0m Rolled back to the retained verified binary.");
        return;
    }

    if args.iter().any(|a| a == "--unpin") {
        if let Err(e) = crate::core::config::Config::update_global(|cfg| {
            cfg.updates.pinned_version = None;
        }) {
            say_err!("  \x1b[31m✗\x1b[0m Cannot clear update pin: {e}");
            std::process::exit(1);
        }
        say!("  \x1b[32m✓\x1b[0m Update pin cleared; scheduled updates follow latest.");
        return;
    }

    if let Some(pos) = args.iter().position(|a| a == "--pin") {
        let value = args.get(pos + 1).map(String::as_str).unwrap_or("");
        if !looks_like_version(value) {
            say_err!("  \x1b[31m✗\x1b[0m `--pin` requires a release version such as 3.8.5.");
            std::process::exit(1);
        }
        let normalized = value.trim_start_matches('v').to_string();
        if let Err(e) = crate::core::config::Config::update_global(|cfg| {
            cfg.updates.pinned_version = Some(normalized.clone());
        }) {
            say_err!("  \x1b[31m✗\x1b[0m Cannot persist update pin: {e}");
            std::process::exit(1);
        }
        say!("  \x1b[32m✓\x1b[0m Update pin set to v{normalized}.");
    }

    // #447: `lean-ctx update <version>` installs a specific tagged release
    // instead of the latest (e.g. to compare against an older build). Only the
    // binary is swapped — data, config and logs are left untouched, exactly
    // like a normal update.
    let explicit_target = match parse_target_version(args) {
        None => None,
        Some(v) if looks_like_version(v) => Some(v.trim_start_matches('v').to_string()),
        Some(other) => {
            say_err!("  \x1b[31m✗\x1b[0m '{other}' is not a valid version.");
            say_err!(
                "  \x1b[2mUsage: lean-ctx update [<version>]   (e.g. lean-ctx update 3.8.5)\x1b[0m"
            );
            say_err!(
                "  \x1b[2mAvailable versions: https://github.com/yvgude/lean-ctx/releases\x1b[0m"
            );
            std::process::exit(1);
        }
    };
    let global_config = crate::core::config::Config::load_global();
    let config_for_run = Some(crate::core::config::Config::load());
    let target_version = explicit_target.or_else(|| global_config.updates.pinned_version.clone());
    let pinned = target_version.is_some();

    // #335: An automatic run (`--quiet`/`--scheduled`) must obey config.toml.
    // A user who sets `updates.auto_update = false` after a scheduler was
    // installed expects auto-updates to stop. Since editing config doesn't
    // uninstall the scheduler, the next scheduled tick re-checks config here,
    // self-heals (removes the orphaned scheduler) and bails. `notify_only`
    // downgrades the run to a check (never installs). Manual `lean-ctx update`
    // (no `--quiet`/`--scheduled`) is an explicit action and always proceeds.
    if (quiet || scheduled) && !check_only {
        let cfg = config_for_run
            .clone()
            .unwrap_or_else(crate::core::config::Config::load);
        match automatic_update_gate(cfg.updates.auto_update, cfg.updates.notify_only) {
            AutoUpdateGate::Skip => {
                if let Err(e) = crate::core::update_scheduler::remove_schedule() {
                    tracing::warn!(
                        "auto-update disabled in config; failed to remove orphaned scheduler: {e}"
                    );
                } else {
                    tracing::info!(
                        "auto-update disabled (updates.auto_update=false): skipped scheduled update and removed orphaned scheduler"
                    );
                }
                return;
            }
            AutoUpdateGate::NotifyOnly => {
                check_only = true;
            }
            AutoUpdateGate::Proceed => {}
        }
    }

    if !quiet {
        say!();
        let title = match mode {
            UpdateMode::Normal => "lean-ctx updater",
            UpdateMode::EnableGpu => "lean-ctx GPU enablement",
        };
        say!("  \x1b[1m◆ {title}\x1b[0m  \x1b[2mv{CURRENT_VERSION}\x1b[0m");
        say!("  \x1b[2mChecking github.com/yvgude/lean-ctx …\x1b[0m");
    }

    let release = match fetch_release(target_version.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            if let Some(v) = &target_version {
                tracing::error!("Could not fetch lean-ctx v{v}: {e}");
                tracing::error!(
                    "Check the version exists: https://github.com/yvgude/lean-ctx/releases"
                );
            } else {
                tracing::error!("Error fetching release info: {e}");
            }
            std::process::exit(1);
        }
    };

    let target_tag = if let Some(t) = release["tag_name"].as_str() {
        t.trim_start_matches('v').to_string()
    } else {
        tracing::error!("Could not parse release tag from GitHub API.");
        std::process::exit(1);
    };

    let up_to_date = !super::offers_update(&target_tag, CURRENT_VERSION, pinned);
    if up_to_date && mode == UpdateMode::Normal {
        if quiet {
            return;
        }
        if pinned {
            say!("  \x1b[32m✓\x1b[0m Already on v{CURRENT_VERSION}.");
        } else {
            say!("  \x1b[32m✓\x1b[0m Already up to date (v{CURRENT_VERSION}).");
        }
        say!(
            "  \x1b[2mIf your IDE still uses an older version, restart it to reconnect the MCP server.\x1b[0m"
        );
        say!();
        if !check_only {
            if skip_rules {
                say!(
                    "  \x1b[36m\x1b[1mRefreshing installed setup (shell hook, MCP configs — rules skipped)…\x1b[0m"
                );
            } else {
                say!(
                    "  \x1b[36m\x1b[1mRefreshing installed setup (shell hook, MCP configs, rules)…\x1b[0m"
                );
            }
            post_update_rewire(skip_rules, quiet, setup);
            say!();
        } else if dry_run {
            print_rewire_plan(skip_rules, setup);
        }
        return;
    }

    if mode == UpdateMode::EnableGpu && gpu_build_already_installed(up_to_date, force) {
        say!("  \x1b[32m✓\x1b[0m The CUDA build of v{CURRENT_VERSION} is already installed.");
        say!("  \x1b[2mReinstall it with: lean-ctx enable-gpu --force\x1b[0m");
        for line in gpu_next_steps(std::env::consts::OS) {
            say!("  \x1b[2m{line}\x1b[0m");
        }
        say!();
        return;
    }

    if !quiet {
        if pinned {
            say!(
                "  Switching: v{CURRENT_VERSION} → \x1b[1;36mv{target_tag}\x1b[0m  \x1b[2m(data & logs preserved)\x1b[0m"
            );
        } else if target_tag == CURRENT_VERSION {
            say!("  Installing GPU binary for v{CURRENT_VERSION}…");
        } else {
            say!("  Update available: v{CURRENT_VERSION} → \x1b[1;32mv{target_tag}\x1b[0m");
        }
    }

    let asset_name = match mode {
        UpdateMode::Normal => platform_asset_name(),
        UpdateMode::EnableGpu => match gpu_platform_asset_name() {
            Ok(name) => name,
            Err(e) => {
                tracing::error!("{e}");
                std::process::exit(1);
            }
        },
    };

    if dry_run {
        say!(
            "  \x1b[2mDry run: would install {asset_name} (v{target_tag}), then refresh setup.\x1b[0m"
        );
        print_rewire_plan(skip_rules, setup);
        return;
    }
    if check_only {
        match mode {
            UpdateMode::Normal if pinned => {
                say!("Run 'lean-ctx update {target_tag}' to install.");
            }
            UpdateMode::Normal => say!("Run 'lean-ctx update' to install."),
            UpdateMode::EnableGpu => say!("Run 'lean-ctx enable-gpu' to install {asset_name}."),
        }
        return;
    }

    let _update_lock = match acquire_update_lock() {
        Ok(lock) => lock,
        Err(e) => {
            tracing::error!("Cannot start update transaction: {e}");
            std::process::exit(1);
        }
    };
    let current_exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("Cannot locate current executable: {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = recover_pending_transaction(&current_exe) {
        tracing::error!("Refusing update until pending transaction is resolved: {e}");
        std::process::exit(1);
    }

    if !quiet {
        say!("  \x1b[2mDownloading {asset_name} …\x1b[0m");
    }

    let Some(download_url) = find_asset_url(&release, &asset_name) else {
        tracing::error!(
            "No binary found for this platform ({asset_name}) in v{target_tag}. Download manually: https://github.com/yvgude/lean-ctx/releases"
        );
        std::process::exit(1);
    };

    let bytes = match download_bytes(&download_url) {
        Ok(b) => b,
        Err(e) => {
            tracing::error!("Download failed: {e}");
            std::process::exit(1);
        }
    };

    let verified = match verify_download_integrity(&release, &asset_name, &bytes) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("Integrity verification failed: {e}");
            tracing::error!(
                "Refusing to install an unverifiable binary; obtain a release with a valid manifest and SHA256SUMS."
            );
            std::process::exit(1);
        }
    };

    let binary_bytes = match extract_binary(&bytes, &asset_name) {
        Ok(binary) if !binary.is_empty() => binary,
        Ok(_) => {
            tracing::error!("Release archive contained an empty lean-ctx binary");
            std::process::exit(1);
        }
        Err(e) => {
            tracing::error!("Failed to extract verified binary: {e}");
            std::process::exit(1);
        }
    };

    if !constant_time_eq(
        verified.payload_sha256.as_bytes(),
        sha256_hex(&binary_bytes).as_bytes(),
    ) {
        tracing::error!("Extracted binary digest does not match the signed release manifest");
        std::process::exit(1);
    }

    let transaction = match prepare_update_transaction(
        &current_exe,
        &asset_name,
        &target_tag,
        &verified,
        &binary_bytes,
    ) {
        Ok(transaction) => transaction,
        Err(e) => {
            tracing::error!("Refusing update because rollback state is not safe: {e}");
            std::process::exit(1);
        }
    };

    // Whether this instance's daemon runs before the swap (the swap may stop or
    // rename it): only such a daemon is restarted on the new binary afterwards.
    // A daemon autostarted between this check and the swap (by the proxy, say)
    // counts as not running and stays on the old binary until its next restart.
    let daemon_pid = crate::daemon::verified_daemon().map(|daemon| daemon.pid);
    // The PID launchd/systemd runs for the autostart unit, to tell a supervised
    // daemon from one started by hand next to an installed unit.
    let supervised_pid = daemon_pid.and_then(|_| crate::daemon_autostart::supervised_pid());

    if let Err(e) = execute_prepared_transaction(&transaction, &current_exe) {
        tracing::error!("Failed to complete durable update transaction: {e}");
        std::process::exit(1);
    }
    // The new binary is in place now, unless Windows deferred the swap to a
    // helper that runs after this process exits (binary locked).
    let swap_landed = std::fs::read(&current_exe)
        .is_ok_and(|bytes| super::transaction::binary_matches(&bytes, &transaction.target_active));

    if quiet {
        say!("  lean-ctx v{CURRENT_VERSION} → v{target_tag}");
    } else {
        say!();
        if pinned {
            say!("  \x1b[1;32m✓ Now running lean-ctx v{target_tag}\x1b[0m");
        } else if mode == UpdateMode::EnableGpu {
            say!("  \x1b[1;32m✓ Enabled lean-ctx GPU binary v{target_tag}\x1b[0m");
        } else {
            say!("  \x1b[1;32m✓ Updated to lean-ctx v{target_tag}\x1b[0m");
        }
        say!("  \x1b[2mBinary: {}\x1b[0m", current_exe.display());
        if mode == UpdateMode::EnableGpu {
            for line in gpu_next_steps(std::env::consts::OS) {
                say!("  \x1b[2m{line}\x1b[0m");
            }
        }
    }

    if !quiet {
        say!();
        if skip_rules {
            say!(
                "  \x1b[36m\x1b[1mRefreshing installed setup (shell hook, MCP configs — rules skipped)…\x1b[0m"
            );
        } else {
            say!(
                "  \x1b[36m\x1b[1mRefreshing installed setup (shell hook, MCP configs, rules)…\x1b[0m"
            );
        }
    }
    post_update_rewire(skip_rules, quiet, setup);

    // After the setup refresh, so the daemon starts with the migrated config.
    let os = std::env::consts::OS;
    let daemon_context = super::rewire::RestartContext {
        was_running: daemon_pid.is_some(),
        swap_landed,
        unattended: super::rewire::unattended_run(
            os,
            scheduled,
            quiet,
            crate::core::pathutil::process_is_tcc_standalone(),
        ),
        already_restarted: super::rewire::restarted_by_rewrap(
            os,
            crate::daemon_autostart::is_installed(),
            daemon_pid,
            supervised_pid,
        ),
    };
    super::rewire::restart_daemon_after_update(daemon_context, &target_tag, &current_exe, quiet);

    if !quiet {
        say!();
        crate::terminal_ui::print_logo_animated();
        say!();
        say!("  \x1b[33m\x1b[1m⟳ Restart your IDE and shell to activate the new version.\x1b[0m");
        say!("    \x1b[2mClose and re-open Cursor, VS Code, Claude Code, etc. completely.\x1b[0m");
        say!("    \x1b[2mThe MCP server must reconnect to use the updated binary.\x1b[0m");
        say!(
            "    \x1b[2m{}\x1b[0m",
            crate::shell_hook::reload_aliases_hint()
        );
    }
    say!();

    if !quiet
        && !crate::core::update_scheduler::has_user_decided()
        && crate::core::host_env::stdin_is_terminal()
    {
        say_inline!("  Want to get updates like this automatically? \x1b[1m[y/N]\x1b[0m ");
        use std::io::Write;
        std::io::stdout().flush().ok();
        let mut input = String::new();
        if std::io::stdin().read_line(&mut input).is_ok() {
            let answer = input.trim().to_lowercase();
            if answer == "y" || answer == "yes" {
                let cfg = crate::core::config::Config::load();
                let hours = cfg.updates.check_interval_hours;
                match crate::core::update_scheduler::install_schedule(hours) {
                    Ok(info) => {
                        match crate::core::update_scheduler::set_auto_update(true, false, hours) {
                            Ok(()) => {
                                say!("  \x1b[32m✓\x1b[0m {info}");
                                say!(
                                    "  \x1b[2mDisable anytime: lean-ctx update --schedule off\x1b[0m"
                                );
                            }
                            Err(e) => say!("  \x1b[33m⚠\x1b[0m {}", schedule_not_saved(false, &e)),
                        }
                    }
                    Err(e) => say!("  \x1b[33m⚠\x1b[0m Could not set up scheduler: {e}"),
                }
            } else {
                if let Err(e) = crate::core::update_scheduler::set_auto_update(false, false, 6) {
                    say!("  \x1b[33m⚠\x1b[0m Could not save this choice: {e}");
                }
                say!("  \x1b[2m○ Skipped — enable later: lean-ctx update --schedule\x1b[0m");
            }
        }
    }
}

/// Message for a schedule that was installed while its setting was not saved.
/// Scheduled runs follow config.toml, so the schedule alone changes nothing.
fn schedule_not_saved(notify_only: bool, error: &str) -> String {
    let command = if notify_only {
        "lean-ctx update --schedule notify"
    } else {
        "lean-ctx update --schedule"
    };
    format!(
        "The update schedule was installed, but its setting could not be saved: {error}\n  \
         Scheduled runs follow config.toml. Fix the problem, then run: {command}"
    )
}

fn save_schedule_setting_or_exit(notify_only: bool, hours: u64) {
    if let Err(e) = crate::core::update_scheduler::set_auto_update(true, notify_only, hours) {
        say_err!("  \x1b[31m✗\x1b[0m {}", schedule_not_saved(notify_only, &e));
        std::process::exit(1);
    }
}
