// SPDX-License-Identifier: Apache-2.0
use lean_ctx_time::UtcDateTime;

use lean_ctx::core::editor_registry::{EditorTarget, WriteAction, WriteOptions};
use lean_ctx::core::portable_binary::resolve_agent_binary;
use lean_ctx_ext::core::setup_report::{PlatformInfo, SetupItem, SetupReport, SetupStepReport};
use lean_ctx_hooks::hooks::{HookMode, recommend_hook_mode};

use super::helpers::shorten_path;
use super::index_build::{may_autoindex_cwd, spawn_index_build_background};
use super::mcp::configure_agent_mcp_with_rule_steering;
use super::options::SetupOptions;

pub fn run_setup_with_options(opts: &SetupOptions) -> Result<SetupReport, String> {
    let _quiet_guard = opts.json.then(lean_ctx::core::runtime_flags::scoped_quiet);
    let started_at = UtcDateTime::now();
    let home = lean_ctx::core::home::resolve_home_dir()
        .ok_or_else(|| "Cannot determine home directory".to_string())?;
    let binary = resolve_agent_binary();
    let home_str = home.to_string_lossy().to_string();

    // Only the selected tools are touched; the rest are reported, not written.
    let all_targets = lean_ctx::core::editor_registry::build_targets(&home);
    let scope = super::agent_selection::scope_for_run(
        &home,
        &all_targets,
        opts.agents.as_ref(),
        opts.refresh_only,
    );
    let (targets, deselected): (Vec<EditorTarget>, Vec<EditorTarget>) = all_targets
        .into_iter()
        .partition(|t| scope.allows(&t.agent_key));
    let allows = |key: &str| scope.allows(key);

    let cfg = lean_ctx::core::config::Config::load();
    let update_mcp = cfg.setup.should_update_mcp();
    let should_inject = should_inject_rules(opts, cfg.setup.should_inject_rules());
    let allow_rule_steering = should_allow_rule_steering(opts, &cfg);
    let should_install_skills = should_inject_skills(opts, cfg.setup.should_inject_skills());

    if opts.dry_run {
        let steps = super::dry_run::plan_steps(&super::dry_run::PlanInput {
            opts,
            home: &home,
            scope: &scope,
            targets: &targets,
            deselected: &deselected,
            update_mcp,
            inject_rules: should_inject,
            inject_skills: should_install_skills,
        });
        return Ok(build_setup_report(started_at, steps));
    }

    // Commit to the XDG layout (and drain any residual ~/.lean-ctx) so a stray
    // marker can never re-collapse config/data/state/cache later (GL #623).
    lean_ctx::core::layout_pin::heal();
    // This binary writes the setup now: an older build's silent refresh
    // (a server or daemon still running after an update) yields to it.
    lean_ctx_hooks::hooks::setup_writer::record();

    // Before the MCP/rules/hook steps, which then leave a governor host alone.
    let governor_step = build_governor_step(opts, &home, &targets, &allows);
    let mut editor_step = build_editor_step(
        opts,
        &home_str,
        &binary,
        &targets,
        update_mcp,
        allow_rule_steering,
    );
    editor_step
        .items
        .extend(deselected_items(&deselected, &home_str));
    let mut steps = vec![
        build_shell_hook_step(opts, &binary),
        build_daemon_step(opts),
        editor_step,
        build_rules_step(opts, &home, should_inject, &allows),
    ];
    steps.extend(governor_step);

    if let Some(step) = build_rules_dedup_step(&home, should_inject) {
        steps.push(step);
    }
    if let Some(step) = build_skill_step(&home, should_install_skills, &allows) {
        steps.push(step);
    }
    if let Some(step) = build_agent_hooks_step(&targets, update_mcp, allow_rule_steering) {
        steps.push(step);
    }

    steps.extend([
        super::intelligence::report(!opts.refresh_only),
        build_tool_profile_step(),
        build_proxy_step(opts, &home),
        build_doctor_compact_step(),
    ]);
    if let Some(step) = build_claude_mod_step(opts, &targets) {
        steps.push(step);
    }
    if let Some(keys) = &opts.agents {
        steps.push(build_selection_step(keys));
    }

    maybe_add_project_root_warning(&mut steps);
    maybe_spawn_background_index();
    maybe_enable_ide_config_access(opts);

    let report = build_setup_report(started_at, steps);
    persist_setup_report(&report)?;
    if report.success {
        let successful_names = report
            .steps
            .iter()
            .filter(|step| step.name == "editors")
            .flat_map(|step| &step.items)
            .filter(|item| matches!(item.status.as_str(), "created" | "updated" | "already"))
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>();
        let integrations = targets
            .iter()
            .filter(|target| successful_names.contains(&target.name))
            .map(|target| target.agent_key.clone())
            .collect::<Vec<_>>();
        if let Err(error) =
            lean_ctx::core::telemetry_aggregate::record_setup_completion(integrations)
        {
            tracing::debug!("telemetry setup aggregate unavailable: {error}");
        }
    }

    Ok(report)
}

pub(super) fn setup_step(name: &str) -> SetupStepReport {
    SetupStepReport {
        name: name.to_string(),
        ok: true,
        items: Vec::new(),
        warnings: Vec::new(),
        errors: Vec::new(),
    }
}

/// Installed tools outside the agent selection: reported, never written.
pub(super) fn deselected_items(deselected: &[EditorTarget], home_str: &str) -> Vec<SetupItem> {
    deselected
        .iter()
        .filter(|t| t.detect_path.exists())
        .map(|t| SetupItem {
            name: t.name.to_string(),
            status: "deselected".to_string(),
            path: Some(shorten_path(&t.config_path.to_string_lossy(), home_str)),
            note: Some(format!(
                "not in the agent selection; connect: lean-ctx init --agent {}",
                t.agent_key
            )),
        })
        .collect()
}

/// `--agents` records the choice so later updates refresh exactly these tools.
fn build_selection_step(keys: &std::collections::BTreeSet<String>) -> SetupStepReport {
    let mut step = setup_step("agent_selection");
    let list = keys.iter().cloned().collect::<Vec<_>>().join(",");
    match super::agent_selection::save_selection(keys) {
        Ok(()) => step.items.push(SetupItem {
            name: "setup.agents".to_string(),
            status: "saved".to_string(),
            path: None,
            note: Some(if list.is_empty() {
                "none".to_string()
            } else {
                list
            }),
        }),
        Err(e) => {
            step.ok = false;
            step.errors.push(e);
        }
    }
    step
}

/// What the update's setup refresh does with an integration: an update
/// replaces the binary and refreshes what the user installed, and never adds
/// a shell hook, agent aliases or an autostart unit (launch 09.12.2026).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RefreshScope {
    /// Not a refresh (`setup`, `init`): install as asked.
    Install,
    /// A refresh of an installed integration.
    Refresh,
    /// A refresh, but the integration is not installed: left alone.
    LeaveAlone,
}

pub(super) fn refresh_scope(refresh_only: bool, installed: bool) -> RefreshScope {
    match (refresh_only, installed) {
        (false, _) => RefreshScope::Install,
        (true, true) => RefreshScope::Refresh,
        (true, false) => RefreshScope::LeaveAlone,
    }
}

fn build_shell_hook_step(opts: &SetupOptions, _binary: &str) -> SetupStepReport {
    let mut shell_step = setup_step("shell_hook");
    if refresh_scope(opts.refresh_only, lean_ctx::shell_hook::is_installed())
        == RefreshScope::LeaveAlone
    {
        shell_step.items.push(SetupItem {
            name: "universal_shell_hook".to_string(),
            status: "skipped".to_string(),
            path: None,
            note: Some(
                "not installed; an update adds none. Install: lean-ctx init --global".to_string(),
            ),
        });
        return shell_step;
    }
    if !opts.non_interactive || opts.yes {
        if opts.json {
            crate::cli::cmd_init_quiet(&["--global".to_string()]);
        } else {
            crate::cli::cmd_init(&["--global".to_string()]);
        }
        lean_ctx::shell_hook::install_all(opts.json);
        #[cfg(not(windows))]
        {
            // Same stable PATH entry `init` embeds in the hook (#1851).
            let binary = lean_ctx::core::portable_binary::stable_shell_binary(_binary);
            let hook_content = crate::cli::generate_hook_posix(&binary);
            if lean_ctx::shell::is_container() {
                crate::cli::write_env_sh_for_containers(&hook_content);
                shell_step.items.push(SetupItem {
                    name: "env_sh".to_string(),
                    status: "created".to_string(),
                    path: Some(lean_ctx::core::paths::config_dir().map_or_else(
                        |_| "~/.config/lean-ctx/env.sh".to_string(),
                        |d| d.join("env.sh").to_string_lossy().to_string(),
                    )),
                    note: Some("Docker/CI helper (BASH_ENV / CLAUDE_ENV_FILE)".to_string()),
                });
            } else {
                shell_step.items.push(SetupItem {
                    name: "env_sh".to_string(),
                    status: "skipped".to_string(),
                    path: None,
                    note: Some("not a container environment".to_string()),
                });
            }
        }
        shell_step.items.push(SetupItem {
            name: "init --global".to_string(),
            status: "ran".to_string(),
            path: None,
            note: None,
        });
        shell_step.items.push(SetupItem {
            name: "universal_shell_hook".to_string(),
            status: "installed".to_string(),
            path: None,
            note: Some("~/.zshenv, ~/.bashenv, agent aliases".to_string()),
        });
    } else {
        shell_step
            .warnings
            .push("non_interactive_without_yes: shell hook not installed (use --yes)".to_string());
        shell_step.ok = false;
        shell_step.items.push(SetupItem {
            name: "init --global".to_string(),
            status: "skipped".to_string(),
            path: None,
            note: Some("requires --yes in --non-interactive mode".to_string()),
        });
    }
    shell_step
}

fn build_daemon_step(opts: &SetupOptions) -> SetupStepReport {
    use lean_ctx::daemon_autostart::{self as autostart, Supervision};
    let mut daemon_step = setup_step("daemon");
    // The updater restarts a running daemon on the new binary itself; a
    // refresh never installs an autostart unit nor starts a daemon.
    if refresh_scope(opts.refresh_only, autostart::is_installed()) == RefreshScope::LeaveAlone {
        daemon_step.items.push(SetupItem {
            name: "serve --daemon".to_string(),
            status: "skipped".to_string(),
            path: None,
            note: Some(
                "no autostart unit; an update adds none. Enable: lean-ctx daemon enable"
                    .to_string(),
            ),
        });
        return daemon_step;
    }
    // Supervised where the platform has a supervisor: the daemon starts at
    // login and restarts after a crash, so Cloud's background sync never
    // depends on a daemon started by hand. A supervised daemon is
    // restarted to load this build.
    let supervision = if cfg!(test) {
        Supervision::Skipped
    } else {
        autostart::ensure_supervised(true)
    };
    match supervision {
        Supervision::Already | Supervision::Installed => {
            daemon_step.items.push(SetupItem {
                name: "serve --daemon".to_string(),
                status: if supervision == Supervision::Already {
                    "restarted"
                } else {
                    "supervised"
                }
                .to_string(),
                path: autostart::service_file_path().map(|p| p.display().to_string()),
                note: Some(autostart::supervision_line(supervision).unwrap_or_else(|| {
                    "supervised: starts at login and restarts after a crash".to_string()
                })),
            });
            return daemon_step;
        }
        Supervision::Failed => daemon_step.warnings.push(
            "the daemon could not be set up to start by itself (run `lean-ctx daemon enable`); started without supervision".to_string(),
        ),
        Supervision::Skipped => {}
    }
    let was_running = lean_ctx::daemon::is_daemon_running();
    if was_running {
        let _ = lean_ctx::daemon::stop_daemon();
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    match lean_ctx::daemon::start_daemon(&[]) {
        Ok(()) => {
            let action = if was_running { "restarted" } else { "started" };
            daemon_step.items.push(SetupItem {
                name: "serve --daemon".to_string(),
                status: action.to_string(),
                path: Some(lean_ctx::daemon::daemon_addr().display()),
                note: Some("CLI commands can route via IPC when running".to_string()),
            });
        }
        Err(e) => {
            daemon_step
                .warnings
                .push(format!("daemon start failed (non-fatal): {e}"));
            daemon_step.items.push(SetupItem {
                name: "serve --daemon".to_string(),
                status: "skipped".to_string(),
                path: None,
                note: Some(format!("optional — {e}")),
            });
        }
    }
    daemon_step
}

fn build_editor_step(
    opts: &SetupOptions,
    home_str: &str,
    binary: &str,
    targets: &[EditorTarget],
    update_mcp: bool,
    allow_rule_steering: bool,
) -> SetupStepReport {
    let mut editor_step = setup_step("editors");
    for target in targets {
        let short_path = shorten_path(&target.config_path.to_string_lossy(), home_str);
        if !target.detect_path.exists() {
            editor_step.items.push(SetupItem {
                name: target.name.to_string(),
                status: "not_detected".to_string(),
                path: Some(short_path),
                note: None,
            });
            continue;
        }

        let mode = lean_ctx_hooks::hooks::governor_default::display_mode(
            &target.agent_key,
            std::path::Path::new(home_str),
            if target.agent_key.is_empty() {
                HookMode::Mcp
            } else {
                recommend_hook_mode(&target.agent_key)
            },
        );

        if !update_mcp {
            editor_step.items.push(SetupItem {
                name: target.name.to_string(),
                status: "skipped".to_string(),
                path: Some(short_path),
                note: Some(format!(
                    "mode={mode}; MCP registration skipped (auto_update_mcp=false)"
                )),
            });
            continue;
        }

        let res = lean_ctx::core::editor_registry::write_config_with_options_and_rule_steering(
            target,
            binary,
            WriteOptions {
                overwrite_invalid: opts.fix,
            },
            allow_rule_steering,
        );
        match res {
            Ok(w) => {
                let note_parts: Vec<String> = [Some(format!("mode={mode}")), w.note]
                    .into_iter()
                    .flatten()
                    .collect();
                editor_step.items.push(SetupItem {
                    name: target.name.to_string(),
                    status: match w.action {
                        WriteAction::Created => "created".to_string(),
                        WriteAction::Updated => "updated".to_string(),
                        WriteAction::Already => "already".to_string(),
                    },
                    path: Some(short_path),
                    note: Some(note_parts.join("; ")),
                });
            }
            Err(e) => {
                editor_step.ok = false;
                editor_step.items.push(SetupItem {
                    name: target.name.to_string(),
                    status: "error".to_string(),
                    path: Some(short_path),
                    note: Some(e),
                });
            }
        }
    }
    editor_step
}

/// The governor default per host that has one (a new Claude Code install
/// gets governor-mcp, an automatic 3.12.1 migration is switched back; every
/// existing or pinned setup is left to the standard steps). The notice is
/// printed once, here.
fn build_governor_step(
    opts: &SetupOptions,
    home: &std::path::Path,
    targets: &[EditorTarget],
    allows: &dyn Fn(&str) -> bool,
) -> Option<SetupStepReport> {
    use lean_ctx_hooks::hooks::governor_default::{Outcome, apply_for_targets};
    // `[setup] manage_hooks = false` (#1879): an update leaves hand-picked
    // hook entries alone; only an explicit setup or init switches them.
    if opts.refresh_only && !lean_ctx::core::config::Config::load().setup.manage_hooks {
        return None;
    }
    let mut step = setup_step("governor");
    for (host, outcome) in apply_for_targets(home, targets, allows) {
        if outcome.ran_steps() {
            let _ = super::agent_selection::remember_connected_agent(host.key);
        }
        let notice = outcome.notice(host);
        if !opts.json
            && let Some(text) = &notice
        {
            eprintln!("  \u{2139} {text}");
        }
        let status = match &outcome {
            Outcome::Installed(_) => "created",
            Outcome::Restored { .. } | Outcome::RuleModesEnabled(_) | Outcome::Completed => {
                "updated"
            }
            Outcome::AlreadyGovernor => "already",
            Outcome::Pinned(_) | Outcome::Standard => "skipped",
        };
        let note = match &outcome {
            Outcome::Pinned(mode) => format!("pinned mode {mode}"),
            Outcome::Standard => "standard setup kept".to_string(),
            Outcome::AlreadyGovernor => "governor setup".to_string(),
            _ => notice.unwrap_or_default(),
        };
        step.items.push(SetupItem {
            name: host.name.to_string(),
            status: status.to_string(),
            path: None,
            note: Some(note),
        });
    }
    (!step.items.is_empty()).then_some(step)
}

fn should_inject_rules(opts: &SetupOptions, config_value: bool) -> bool {
    if opts.skip_rules {
        false
    } else if opts.force_inject_rules {
        true
    } else if opts.yes && opts.non_interactive {
        config_value
    } else {
        true
    }
}

fn should_allow_rule_steering(opts: &SetupOptions, cfg: &lean_ctx::core::config::Config) -> bool {
    // `rules_injection=off` is absolute: #1599 established "off means off,
    // on every channel". The setup force flag must not resurrect steering.
    if cfg.rules_injection_effective() == lean_ctx::core::config::RulesInjection::Off {
        return false;
    }

    // An explicit skip wins even if the caller also passed force.
    if opts.skip_rules {
        return false;
    }

    // `--force-inject-rules` explicitly overrides setup.auto_inject_rules=false,
    // but not the stronger rules_injection=off policy above.
    if opts.force_inject_rules {
        return true;
    }

    // A fresh/default setup may intentionally skip standalone rule files,
    // but None is not an explicit steering opt-out. Only the central
    // decline policy (or the stronger gates above) should suppress steering.
    !cfg.declines_rule_steering()
}

fn should_inject_skills(opts: &SetupOptions, config_value: bool) -> bool {
    should_inject_rules(opts, config_value)
}

fn build_rules_step(
    opts: &SetupOptions,
    home: &std::path::Path,
    should_inject: bool,
    allows: &dyn Fn(&str) -> bool,
) -> SetupStepReport {
    let mut rules_step = setup_step("agent_rules");
    if should_inject {
        let rules_result = lean_ctx::rules_inject::inject_rules_where(home, allows);
        for n in rules_result.injected {
            rules_step.items.push(SetupItem {
                name: n,
                status: "injected".to_string(),
                path: None,
                note: None,
            });
        }
        for n in rules_result.updated {
            rules_step.items.push(SetupItem {
                name: n,
                status: "updated".to_string(),
                path: None,
                note: None,
            });
        }
        for n in rules_result.already {
            rules_step.items.push(SetupItem {
                name: n,
                status: "already".to_string(),
                path: None,
                note: None,
            });
        }
        if !rules_result.backed_up.is_empty() {
            for bak in &rules_result.backed_up {
                rules_step.items.push(SetupItem {
                    name: "backup".to_string(),
                    status: "created".to_string(),
                    path: Some(bak.clone()),
                    note: Some("previous version backed up".to_string()),
                });
            }
        }
        for e in rules_result.errors {
            rules_step.ok = false;
            rules_step.errors.push(e);
        }
    } else {
        let reason = if opts.skip_rules {
            "--skip-rules flag set"
        } else {
            "auto_inject_rules not enabled (run `lean-ctx setup` or set auto_inject_rules = true)"
        };
        rules_step.items.push(SetupItem {
            name: "agent_rules".to_string(),
            status: "skipped".to_string(),
            path: None,
            note: Some(reason.to_string()),
        });
    }
    rules_step
}

fn build_rules_dedup_step(home: &std::path::Path, should_inject: bool) -> Option<SetupStepReport> {
    if !should_inject {
        return None;
    }
    let mut dedup_step = setup_step("rules_dedup");
    let project = std::env::current_dir().unwrap_or_else(|_| home.to_path_buf());
    for line in crate::cli::rules_dedup::auto_apply(home, &project) {
        let failed = line.starts_with("FAILED");
        if failed {
            dedup_step.warnings.push(line.clone());
        }
        dedup_step.items.push(SetupItem {
            name: "dedup".to_string(),
            status: if failed { "failed" } else { "applied" }.to_string(),
            path: None,
            note: Some(line),
        });
    }
    Some(dedup_step)
}

fn build_skill_step(
    home: &std::path::Path,
    should_install_skills: bool,
    allows: &dyn Fn(&str) -> bool,
) -> Option<SetupStepReport> {
    let mut skill_step = setup_step("skill_files");
    if should_install_skills {
        let skill_results = lean_ctx::rules_inject::install_skills_where(home, allows);
        for (name, is_new) in &skill_results {
            skill_step.items.push(SetupItem {
                name: name.clone(),
                status: if *is_new { "installed" } else { "already" }.to_string(),
                path: None,
                note: Some("SKILL.md".to_string()),
            });
        }
    } else {
        skill_step.items.push(SetupItem {
            name: "skill_files".to_string(),
            status: "skipped".to_string(),
            path: None,
            note: Some("auto_inject_skills not enabled".to_string()),
        });
    }
    (!skill_step.items.is_empty()).then_some(skill_step)
}

fn build_agent_hooks_step(
    targets: &[EditorTarget],
    update_mcp: bool,
    allow_rule_steering: bool,
) -> Option<SetupStepReport> {
    let mut hooks_step = setup_step("agent_hooks");

    for target in targets {
        if !target.detect_path.exists() || target.agent_key.is_empty() {
            continue;
        }

        // The governor step ran first (`apply_for_targets`); a host that has the
        // governor now only gets its hooks re-rendered.
        if let Some(home) = lean_ctx::core::home::resolve_home_dir()
            && let Some(host) = lean_ctx_hooks::hooks::governor_default::host(&target.agent_key)
            && (host.is_installed)(&home)
        {
            (host.refresh)(&home);
            let arm = if host.key == "claude"
                && lean_ctx_hooks::hooks::agents::claude_governor::installed_arm(&home)
                    == Some(
                        lean_ctx_hooks::hooks::agents::claude_governor::GovernorArm::McpDeferred,
                    ) {
                "mode=governor-mcp; lean-ctx MCP server with deferred tools"
            } else {
                "mode=governor; no MCP server"
            };
            hooks_step.items.push(SetupItem {
                name: format!("{} hooks", target.name),
                status: "installed".to_string(),
                path: Some(target.detect_path.to_string_lossy().to_string()),
                note: Some(format!("{arm} (switch back: {})", host.switch_back)),
            });
            continue;
        }

        let mode = recommend_hook_mode(&target.agent_key);

        if allow_rule_steering {
            lean_ctx_hooks::hooks::install_agent_hook_with_mode(&target.agent_key, true, mode);
        } else {
            lean_ctx_hooks::hooks::install_agent_runtime_hook_with_mode(
                &target.agent_key,
                true,
                mode,
            );
        }

        let mcp_note = if update_mcp {
            match configure_agent_mcp_with_rule_steering(&target.agent_key, allow_rule_steering) {
                Ok(()) => "; MCP config updated".to_string(),
                Err(e) => format!("; MCP config skipped: {e}"),
            }
        } else {
            "; MCP registration skipped (auto_update_mcp=false)".to_string()
        };

        let mode = lean_ctx::core::home::resolve_home_dir().map_or_else(
            || mode.to_string(),
            |home| {
                lean_ctx_hooks::hooks::governor_default::display_mode(
                    &target.agent_key,
                    &home,
                    mode,
                )
            },
        );
        hooks_step.items.push(SetupItem {
            name: format!("{} hooks", target.name),
            status: "installed".to_string(),
            path: Some(target.detect_path.to_string_lossy().to_string()),
            note: Some(format!(
                "mode={mode}; merge-based install/repair (preserves other hooks/plugins){mcp_note}"
            )),
        });
    }

    (!hooks_step.items.is_empty()).then_some(hooks_step)
}

/// The lean-ctx Claude Code mod (cockpit, wake, a focused tool surface) is set
/// up wherever Claude Code can host it — by setup and by the post-update rewire
/// alike — and an installed one is rolled forward to this engine. It runs
/// inside Claude Code, so the report says what was installed and how to remove
/// it, and a removal (`lean-ctx claude-mod uninstall`) is never undone here.
fn build_claude_mod_step(opts: &SetupOptions, targets: &[EditorTarget]) -> Option<SetupStepReport> {
    use lean_ctx_hooks::hooks::agents::claude_mod::{self, ModStatus};
    let claude_present = targets
        .iter()
        .any(|t| t.agent_key == "claude" && t.detect_path.exists());
    if !claude_present {
        return None;
    }
    let mut step = setup_step("claude_mod");
    let item = |status: &str, note: String| SetupItem {
        name: claude_mod::PLUGIN_ID.to_string(),
        status: status.to_string(),
        path: claude_mod::marketplace_dir()
            .ok()
            .map(|p| p.to_string_lossy().to_string()),
        note: Some(note),
    };
    let quiet = opts.json;
    // governor-mcp: the mod front-loads its configured lean-ctx tools
    // (`front_loaded_tools`, 9 by default), which would put their schemas back
    // into every request. The no-MCP governor has no lean-ctx MCP tools, so
    // there the mod adds nothing the model sees (its hooks key on the server).
    // Setup and the rewire never disable an installed mod: only an explicit
    // `init --mode governor-mcp` does, once (a re-enabled plugin stays on).
    if lean_ctx::core::home::resolve_home_dir()
        .and_then(|h| lean_ctx_hooks::hooks::agents::claude_governor::installed_arm(&h))
        == Some(lean_ctx_hooks::hooks::agents::claude_governor::GovernorArm::McpDeferred)
    {
        step.items.push(item(
            "skipped",
            "governor-mcp setup: the mod would front-load lean-ctx tool schemas \
             (install anyway: lean-ctx claude-mod install)"
                .to_string(),
        ));
        return Some(step);
    }
    match claude_mod::status() {
        status @ (ModStatus::ClaudeMissing(_) | ModStatus::ClaudeTooOld(_)) => {
            step.items.push(item("skipped", status.describe()));
        }
        ModStatus::Current(v) => step.items.push(item("already", v)),
        ModStatus::Stale(_) => match claude_mod::install() {
            Ok(msg) => step.items.push(item("updated", msg)),
            Err(e) => {
                step.warnings
                    .push(format!("claude mod refresh failed: {e}"));
                step.items.push(item("error", e));
            }
        },
        ModStatus::NotInstalled if claude_mod::auto_install_declined() => step.items.push(item(
            "skipped",
            "removed by you — bring it back with: lean-ctx claude-mod install".to_string(),
        )),
        ModStatus::NotInstalled => match claude_mod::install() {
            Ok(msg) => {
                if !quiet {
                    println!("\n  {}", claude_mod::INSTALLED_NOTICE);
                }
                step.items.push(item("created", msg));
            }
            Err(e) => {
                step.warnings
                    .push(format!("claude mod install failed: {e}"));
                step.items.push(item("error", e));
            }
        },
    }
    Some(step)
}

fn build_tool_profile_step() -> SetupStepReport {
    let mut tool_profile_step = setup_step("tool_profile");
    let cfg = lean_ctx::core::config::Config::load();
    if cfg.tool_profile.is_none() && std::env::var("LEAN_CTX_TOOL_PROFILE").is_err() {
        let lazy_count = lean_ctx::tool_defs::core_tool_names().len();
        tool_profile_step.items.push(SetupItem {
            name: "tool_profile".to_string(),
            status: "lean default".to_string(),
            path: None,
            note: Some(format!(
                "{lazy_count} tools advertised, all reachable via ctx_call \
                 (pin more with: lean-ctx tools standard|power)"
            )),
        });
    } else {
        let profile = cfg.tool_profile_effective();
        let overhead_hint = match profile {
            lean_ctx::core::tool_profiles::ToolProfile::Power => {
                "; advertises ALL tool schemas — `lean-ctx tools lean` cuts this to the lazy core"
            }
            _ => "",
        };
        tool_profile_step.items.push(SetupItem {
            name: "tool_profile".to_string(),
            status: "already".to_string(),
            path: None,
            note: Some(format!("profile={}{overhead_hint}", profile.as_str())),
        });
    }
    tool_profile_step
}

fn build_proxy_step(opts: &SetupOptions, home: &std::path::Path) -> SetupStepReport {
    let mut proxy_step = setup_step("proxy");
    if opts.skip_proxy {
        proxy_step.items.push(SetupItem {
            name: "proxy".to_string(),
            status: "skipped".to_string(),
            path: None,
            note: Some("Proxy not enabled (run `lean-ctx proxy enable`)".to_string()),
        });
    } else {
        let proxy_cfg = lean_ctx::core::config::Config::load();
        if proxy_cfg.proxy_enabled == Some(true) {
            let proxy_port = crate::proxy_setup::default_port();
            lean_ctx::proxy_autostart::install(proxy_port, true);
            std::thread::sleep(std::time::Duration::from_millis(500));
            crate::proxy_setup::install_proxy_env(home, proxy_port, opts.json);
            proxy_step.items.push(SetupItem {
                name: "proxy_autostart".to_string(),
                status: "installed".to_string(),
                path: None,
                note: Some("LaunchAgent/systemd auto-start on login".to_string()),
            });
            proxy_step.items.push(SetupItem {
                name: "proxy_env".to_string(),
                status: "configured".to_string(),
                path: None,
                note: Some("ANTHROPIC_BASE_URL, OPENAI_BASE_URL, GEMINI_API_BASE_URL".to_string()),
            });
        } else {
            proxy_step.items.push(SetupItem {
                name: "proxy".to_string(),
                status: "skipped".to_string(),
                path: None,
                note: Some(
                    "Proxy not opted-in (run `lean-ctx proxy enable` to activate)".to_string(),
                ),
            });
        }
    }
    proxy_step
}

fn build_doctor_compact_step() -> SetupStepReport {
    let mut env_step = setup_step("doctor_compact");
    let (passed, total) = crate::doctor::compact_score();
    env_step.items.push(SetupItem {
        name: "doctor".to_string(),
        status: format!("{passed}/{total}"),
        path: None,
        note: None,
    });
    if passed != total {
        env_step.warnings.push(format!(
            "doctor compact not fully passing: {passed}/{total}"
        ));
    }
    env_step
}

fn maybe_add_project_root_warning(steps: &mut Vec<SetupStepReport>) {
    let has_env_root = std::env::var("LEAN_CTX_PROJECT_ROOT").is_ok_and(|v| !v.is_empty());
    let cfg = lean_ctx::core::config::Config::load();
    let has_cfg_root = cfg.project_root.as_ref().is_some_and(|v| !v.is_empty());

    if has_env_root || has_cfg_root {
        return;
    }

    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    let is_home = dirs::home_dir().is_some_and(|h| cwd == h);
    if !is_home {
        return;
    }

    let mut root_step = SetupStepReport {
        name: "project_root".to_string(),
        ok: true,
        items: Vec::new(),
        warnings: vec![
            "No project_root configured. Running from $HOME can cause excessive scanning. \
             Set via: lean-ctx config set project_root /path/to/project"
                .to_string(),
        ],
        errors: Vec::new(),
    };
    root_step.items.push(SetupItem {
        name: "project_root".to_string(),
        status: "unconfigured".to_string(),
        path: None,
        note: Some("Set LEAN_CTX_PROJECT_ROOT or add project_root to config.toml".to_string()),
    });
    steps.push(root_step);
}

fn maybe_spawn_background_index() {
    if let Ok(cwd) = std::env::current_dir()
        && may_autoindex_cwd(&cwd)
        && lean_ctx::core::pathutil::has_project_marker(&cwd)
    {
        spawn_index_build_background(&cwd);
    }
}

fn maybe_enable_ide_config_access(opts: &SetupOptions) {
    if !opts.yes
        || opts.fix
        || lean_ctx::core::config::Config::load()
            .allow_ide_config_dirs
            .is_some()
    {
        return;
    }

    match lean_ctx::core::config::Config::update_global(|c| {
        c.allow_ide_config_dirs = Some(true);
    }) {
        Ok(_) => {
            if !opts.json {
                println!(
                    "  Enabled IDE config access (allow_ide_config_dirs) — \
                     disable: lean-ctx config set allow_ide_config_dirs false"
                );
            }
        }
        Err(e) => tracing::warn!("could not enable IDE config access: {e}"),
    }
}

fn build_setup_report(
    started_at: lean_ctx_time::UtcDateTime,
    steps: Vec<SetupStepReport>,
) -> SetupReport {
    let finished_at = UtcDateTime::now();
    let success = steps.iter().all(|s| s.ok);
    SetupReport {
        schema_version: 1,
        started_at,
        finished_at,
        success,
        platform: PlatformInfo {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
        },
        steps,
        warnings: Vec::new(),
        errors: Vec::new(),
    }
}

fn persist_setup_report(report: &SetupReport) -> Result<(), String> {
    let path = SetupReport::default_path()?;
    let mut content =
        serde_json::to_string_pretty(report).map_err(|e| format!("serialize report: {e}"))?;
    content.push('\n');
    lean_ctx::config_io::write_atomic(&path, &content)
}

#[cfg(test)]
mod rule_steering_policy_tests {
    use super::*;

    /// `rules_injection_effective` prefers `LEAN_CTX_RULES_INJECTION` over the
    /// config, and other tests set it concurrently. Hold the env lock and
    /// clear it so the config under test decides.
    fn without_rules_injection_env() -> lean_ctx::core::data_dir::TestEnvGuard {
        let guard = lean_ctx::core::data_dir::test_env_lock();
        lean_ctx::test_env::remove_var("LEAN_CTX_RULES_INJECTION");
        guard
    }

    #[test]
    fn editor_step_respects_commandcode_rule_steering_policy() {
        let tmp = tempfile::tempdir().unwrap();
        let detect = tmp.path().join("commandcode");
        let config = detect.join("mcp.json");

        std::fs::create_dir_all(&detect).unwrap();

        let target = EditorTarget {
            name: "Command Code",
            agent_key: "commandcode".to_string(),
            detect_path: detect,
            config_path: config.clone(),
            config_type: lean_ctx::core::editor_registry::ConfigType::CommandCode,
        };

        let report = build_editor_step(
            &SetupOptions::default(),
            tmp.path().to_string_lossy().as_ref(),
            "lean-ctx",
            &[target],
            true,
            false,
        );

        assert!(
            report.ok,
            "editor setup should configure MCP successfully: {:?}",
            report.errors
        );

        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(config).unwrap()).unwrap();

        let entry = &json["mcpServers"]["lean-ctx"];

        assert_eq!(entry["command"], "lean-ctx");
        assert!(
            entry.get("instructions").is_none(),
            "the first setup editor writer must not bypass the steering opt-out"
        );
    }

    #[test]
    fn explicit_auto_false_declines_setup_steering() {
        let _env = without_rules_injection_env();
        let mut cfg = lean_ctx::core::config::Config::default();
        cfg.setup.auto_inject_rules = Some(false);

        assert!(!should_allow_rule_steering(&SetupOptions::default(), &cfg));
    }

    #[test]
    fn force_overrides_auto_false_but_not_rules_off() {
        let _env = without_rules_injection_env();
        let force = SetupOptions {
            force_inject_rules: true,
            ..Default::default()
        };

        let mut cfg = lean_ctx::core::config::Config::default();
        cfg.setup.auto_inject_rules = Some(false);

        assert!(
            should_allow_rule_steering(&force, &cfg),
            "--force-inject-rules must override setup.auto_inject_rules=false"
        );

        cfg.rules_injection = Some("off".to_string());

        assert!(
            !should_allow_rule_steering(&force, &cfg),
            "rules_injection=off remains absolute even with force"
        );
    }

    #[test]
    fn skip_rules_wins_over_force() {
        let _env = without_rules_injection_env();
        let opts = SetupOptions {
            skip_rules: true,
            force_inject_rules: true,
            ..Default::default()
        };

        let cfg = lean_ctx::core::config::Config::default();

        assert!(!should_allow_rule_steering(&opts, &cfg));
    }

    #[test]
    fn default_none_and_explicit_true_allow_setup_steering() {
        let _env = without_rules_injection_env();
        let default_cfg = lean_ctx::core::config::Config::default();

        assert!(should_allow_rule_steering(
            &SetupOptions::default(),
            &default_cfg
        ));

        let mut explicit_true = lean_ctx::core::config::Config::default();
        explicit_true.setup.auto_inject_rules = Some(true);

        assert!(should_allow_rule_steering(
            &SetupOptions::default(),
            &explicit_true
        ));
    }
}

#[cfg(test)]
mod update_refresh_scope_tests {
    use super::*;

    /// Launch 09.12.2026 (W3 finding 1): `update` refreshes only what the
    /// user installed; on a bare-binary install it adds no shell hook,
    /// aliases or autostart unit.
    #[test]
    fn update_refresh_never_installs_new_integrations() {
        assert_eq!(refresh_scope(true, false), RefreshScope::LeaveAlone);
        assert_eq!(refresh_scope(true, true), RefreshScope::Refresh);
        // `setup` / `init` still install on request.
        assert_eq!(refresh_scope(false, false), RefreshScope::Install);
        assert_eq!(refresh_scope(false, true), RefreshScope::Install);
    }

    /// The refresh's options are the update's; the shell hook step leaves a
    /// home without a hook alone before touching any rc file.
    #[test]
    fn refresh_options_mark_the_update() {
        let source = include_str!("update_refresh.rs");
        assert!(source.contains("refresh_only: true"));
        let own = include_str!("with_options.rs").replace("\r\n", "\n");
        let hook = &own[own.find("fn build_shell_hook_step").unwrap()..];
        let leave = hook.find("RefreshScope::LeaveAlone").unwrap();
        assert!(leave < hook.find("install_all(").unwrap());
        assert!(leave < hook.find("cmd_init(").unwrap());
        let daemon = &own[own.find("fn build_daemon_step").unwrap()..];
        let leave = daemon.find("RefreshScope::LeaveAlone").unwrap();
        assert!(leave < daemon.find("ensure_supervised(").unwrap());
        assert!(leave < daemon.find("start_daemon(").unwrap());
    }
}
