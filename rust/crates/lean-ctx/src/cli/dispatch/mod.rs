// SPDX-License-Identifier: Apache-2.0
use crate::{doctor, status, token_report, uninstall};
use lean_ctx::shell;
use lean_ctx_ext::{core, heatmap, report};
use lean_ctx_hooks::hook_handlers;

pub mod analytics;
mod app_hint;
mod cmd_help;
mod cockpit_hint;
mod decisions_suggest;
mod evidence;
pub(crate) mod evidence_cost;
mod evidence_landing;
pub(crate) mod evidence_realworld;
pub(crate) mod evidence_report;
pub(crate) mod evidence_workflow;
mod help;
mod lifecycle;
#[cfg(unix)]
mod mcp_instances;
mod network;
mod server;
mod setup_cmd;
#[cfg(unix)]
mod stderr_pump;
pub(crate) mod suggest;
pub mod verify;

#[allow(clippy::wildcard_imports)]
use analytics::*;
#[allow(clippy::wildcard_imports)]
use help::*;
#[allow(clippy::wildcard_imports)]
use lifecycle::*;
#[allow(clippy::wildcard_imports)]
use network::*;
#[allow(clippy::wildcard_imports)]
use server::*;
use setup_cmd::{handle_bootstrap, handle_install, handle_onboard, handle_setup};

pub fn run() {
    // Q13: the group guard and the session starter are minimal modes of this
    // binary. They are decided on the raw arguments, before anything else of
    // the start-up runs, and never return into the normal dispatch.
    #[cfg(unix)]
    if let Some(code) = shell::containment::dispatch_hidden_mode() {
        std::process::exit(code);
    }
    // Windows has no starter process: an Engine asked for session containment
    // joins a kill-on-close job of its own and then runs on as the Engine.
    #[cfg(windows)]
    shell::process_tree::contain_requested_session();

    // The MCP server refreshes stale shell-hook files on start (#1959); the
    // hook generator lives in the CLI, so it is handed to the engine here.
    lean_ctx::shell_hook::register_installed_hook_refresh(super::refresh_installed_shell_hooks);
    // The shell-allowlist policy lives above the Engine; the Engine's exec
    // gate refuses every command until it is registered (fail closed).
    lean_ctx_shell_policy::install();
    lean_ctx_proxy::register_shapers();
    lean_ctx_cloud::register_hooks();
    // Manifests, overhead, discovery cards and docs read the tool catalog
    // from the engine; the tools themselves live in the server layer.
    lean_ctx_server::server::registry::register_tool_catalog();
    // The conformance scorecard measures the read modes with ctx_read's renderer.
    lean_ctx_server::tools::ctx_read::register_conformance_renderer();
    // The launcher's protected supervisor runs brokered shell commands with
    // the server's executor; without it they fail closed.
    #[cfg(unix)]
    lean_ctx_server::server::register_protected_shell_runner();

    let mut args: Vec<String> = std::env::args().collect();

    // On Linux, if the binary was replaced while running, systemd may write
    // the path with " (deleted)" suffix into ExecStart, causing "(deleted)"
    // to appear as an argument. Strip it defensively.
    if args.get(1).is_some_and(|a| a == "(deleted)") {
        args.remove(1);
    }

    match crate::cli::codex_protected_cmd::protected_gitlab_dispatch(&args) {
        Ok(Some(code)) => std::process::exit(code),
        Ok(None) => {}
        Err(error) => {
            eprintln!("Error: {error}");
            std::process::exit(1);
        }
    }

    if !is_server_mode(&args) {
        restore_sigpipe_default();
    }

    let enters_mcp = args.len() == 1 || args.get(1).is_some_and(|a| a == "mcp");
    if !enters_mcp {
        if is_server_mode(&args) {
            lean_ctx_ext::core::logging::init_logging();
        } else {
            lean_ctx_ext::core::logging::init_cli_logging();
        }
    }
    // `<command> --help` only prints usage (#1906): no notice and no counter,
    // so asking for help never creates telemetry state on disk.
    let help_only = args.len() > 1 && cmd_help::is_help_request(&args[1], &args[2..]);
    // Default-on telemetry is disclosed once on the first interactive command;
    // setup and `telemetry` print the same disclosure themselves.
    if !enters_mcp
        && !help_only
        && !is_server_mode(&args)
        && !matches!(args.get(1).map(String::as_str), Some("setup" | "telemetry"))
    {
        lean_ctx::core::telemetry_consent::maybe_show_notice();
        lean_ctx::core::telemetry_notices::maybe_show();
        lean_ctx::core::pathjail_scope::maybe_show_default_notice();
    }
    // Counts the command (from a closed list, never its arguments).
    if !enters_mcp && !help_only && !is_server_mode(&args) {
        lean_ctx::core::telemetry_features::record_cli(&args);
    }

    if args.len() > 1 {
        let rest = args[2..].to_vec();

        if let Some(usage) = cmd_help::guarded_help(&args[1], &rest) {
            print!("{usage}");
            return;
        }
        if let Some(notice) = cmd_help::removed_notice(&args[1]) {
            eprintln!("{notice}");
            std::process::exit(2);
        }
        // Local Read documents of the context / status verbs (`session
        // context --json`, `update status --json`, …); the text forms stay
        // with their commands below.
        if super::local_read::context_part::try_run(&args[1], &rest) {
            return;
        }
        if super::local_read::task_receipt::try_run(&args[1], &rest) {
            return;
        }
        // The team chat for LeanCTX Code (`cloud chat <verb> --json`).
        if super::local_read::chat_part::try_run(&args[1], &rest) {
            return;
        }
        if super::local_read::lease_part::try_run(&args[1], &rest) {
            return;
        }
        if super::local_read::decisions_part::try_run(&args[1], &rest) {
            return;
        }
        if super::local_read::members_part::try_run(&args[1], &rest) {
            return;
        }
        // A top-up of credit (`cloud billing topup [--json]`), before
        // the other billing verbs, which need `--json`.
        if super::local_read::billing_topup::try_run(&args[1], &rest) {
            return;
        }
        // The team's Stripe links for LeanCTX Code (`cloud billing <verb> --json`).
        if super::local_read::billing_part::try_run(&args[1], &rest) {
            return;
        }
        // The hotspot report and refactor plan (`hotspots --json`, §39).
        if super::local_read::hotspots_part::try_run(&args[1], &rest) {
            return;
        }
        // The Cloud model catalog for LeanCTX Code (`cloud models catalog --json`,
        // `models --json`).
        if super::local_read::cloud_models::try_run(&args[1], &rest) {
            return;
        }
        if super::local_read::team_stop_part::try_run(&args[1], &rest) {
            return;
        }
        // The plan versions applied here (`cloud plan updates --json`).
        if super::local_read::plan_part::try_run(&args[1], &rest) {
            return;
        }

        // `decisions suggest|confirm` are routed before the match: the rest
        // of `decisions` is the D1 command and keeps its own arm.
        if args[1] == "decisions"
            && matches!(
                rest.first().map(String::as_str),
                Some("suggest" | "confirm")
            )
        {
            let code = if rest[0] == "confirm" {
                decisions_suggest::run_confirm(&rest[1..])
            } else {
                decisions_suggest::run(&rest[1..])
            };
            if code != 0 {
                std::process::exit(code);
            }
            return;
        }

        match args[1].as_str() {
            "-c" | "exec" => handle_exec(&args, &rest),
            "-t" | "--track" => handle_track(&args),
            "shell" | "--shell" => {
                shell::interactive();
                return;
            }
            "gain" => {
                // Local Read v1 rollups: one JSON document, no hint or footer.
                if super::local_read::usage::try_run("gain", &rest) {
                    return;
                }
                // On a terminal the Cockpit shows these views; the text
                // report stays for scripts, agents and `--terminal`.
                if let cockpit_hint::Handled::Text(hint) =
                    cockpit_hint::redirect(cockpit_hint::gain_route(&rest), &rest)
                {
                    cmd_gain(&rest);
                    cockpit_hint::print_hint(hint.as_deref());
                }
                return;
            }
            "spend" => {
                if super::local_read::usage::try_run("spend", &rest) {
                    return;
                }
                cmd_spend(&rest);
                cockpit_hint::print_footer("spend", &rest);
                return;
            }
            "savings" => {
                cmd_savings(&rest);
                // Only the report table; the ledger subcommands stay quiet.
                if rest.first().is_none_or(|arg| arg.starts_with("--")) {
                    cockpit_hint::print_footer("savings", &rest);
                }
                return;
            }
            "learning" => {
                cmd_learning(&rest);
                return;
            }
            "autopilot" => {
                let code = crate::cli::autopilot_cmd::cmd_autopilot(&rest);
                if code != 0 {
                    std::process::exit(code);
                }
                return;
            }
            "conformance" | "selftest" => {
                cmd_conformance(&rest);
                return;
            }
            "health" => {
                let code = crate::cli::health_cmd::cmd_health(&rest);
                if code != 0 {
                    std::process::exit(code);
                }
                return;
            }
            "finops" => {
                cmd_finops(&rest);
                return;
            }
            "roi" => {
                // Local ROI is individual + free; team views live in LeanCTX | Cloud.
                super::cmd_roi(&rest);
                cockpit_hint::print_footer("report", &rest);
                return;
            }
            "output-savings" | "output_savings" => {
                // #895 Track B: measured (A/B holdout) or estimated output-token
                // reduction. Local + free, like `roi`.
                super::cmd_output_savings(&rest);
                cockpit_hint::print_footer("savings", &rest);
                return;
            }
            "value-report" | "value_report" => {
                super::cmd_value_report(&rest);
                return;
            }
            "evidence-export" => {
                super::cmd_evidence_export(&rest);
                return;
            }
            "evidence" => {
                let code = evidence::run(&rest);
                if code != 0 {
                    std::process::exit(code);
                }
                return;
            }
            "shadow" => {
                super::cmd_shadow(&rest);
                return;
            }
            "triage" => {
                super::cmd_triage(&rest);
                return;
            }
            "scenario" => {
                if let Err(error) = crate::cli::scenario_cmd::cmd_scenario_from_cli(&rest) {
                    eprintln!("scenario: {error}");
                    std::process::exit(2);
                }
                return;
            }
            "token-report" | "report-tokens" => {
                let code = token_report::run_cli(&rest);
                if code != 0 {
                    std::process::exit(code);
                }
                cockpit_hint::print_footer("savings", &rest);
                return;
            }
            "pack" => {
                crate::cli::cmd_pack(&rest);
                return;
            }
            "migrate" => {
                let Some(source) = rest.first() else {
                    eprintln!(
                        "Usage: lean-ctx migrate <headroom|config|task-receipt|legacy-context> [source]"
                    );
                    std::process::exit(2);
                };
                if source == "legacy-context" {
                    if let Err(error) = crate::cli::migrate_legacy::run(&rest[1..]) {
                        eprintln!("Migration failed: {error}");
                        std::process::exit(1);
                    }
                    return;
                }
                let migrate_args = crate::cli::migrate_cmd::MigrateArgs {
                    source: source.clone(),
                    input: rest
                        .iter()
                        .skip(1)
                        .find(|arg| !arg.starts_with("--"))
                        .map(Into::into),
                    dry_run: rest.iter().any(|arg| arg == "--dry-run"),
                    rollback: rest.iter().any(|arg| arg == "--rollback"),
                    force: rest.iter().any(|arg| arg == "--force"),
                };
                if let Err(error) = crate::cli::migrate_cmd::cmd_migrate(&migrate_args) {
                    eprintln!("Migration failed: {error}");
                    std::process::exit(1);
                }
                return;
            }
            "policy" => {
                crate::cli::cmd_policy(&rest);
                return;
            }
            "addon" | "addons" => {
                crate::cli::cmd_addon(&rest);
                return;
            }
            // Subprocess plugins are not coming back. An addon is a signed
            // package: a sandboxed WASM module, or a declared MCP server the
            // user consents to by reading its argv — either way the trust
            // decision is bounded and visible (`lean-ctx addon`).
            "plugin" | "plugins" => {
                eprintln!(
                    "Plugin commands have been removed. Extensions are WASM addons now — \
                     see `lean-ctx addon help`."
                );
                std::process::exit(1);
            }
            "embeddings" => {
                crate::cli::embeddings_cmd::cmd_embeddings(&rest);
                return;
            }
            "model" => {
                crate::cli::model_cmd::cmd_model(&rest);
                return;
            }
            "enable-gpu" | "gpu" => {
                core::updater::enable_gpu(&rest, &crate::setup::UpdateRefresh);
                return;
            }
            "decisions" => {
                crate::cli::decisions_cmd::cmd_decisions(&rest);
                return;
            }
            "rules" => {
                crate::cli::rules_cmd::cmd_rules(&rest);
                return;
            }
            "proof" => {
                crate::cli::cmd_proof(&rest);
                return;
            }
            "value" => {
                crate::cli::cmd_value(&rest);
                cockpit_hint::print_footer("activity", &rest);
                return;
            }
            "prompt-segment" => {
                crate::cli::cmd_prompt_segment(&rest);
                return;
            }
            // Hidden: run by the prepare-commit-msg hook from `init --git-trailer`.
            "git-trailer" => {
                crate::cli::cmd_git_trailer(&rest);
                return;
            }
            "claude-mod" | "claude_mod" => {
                crate::cli::claude_mod_cmd::cmd_claude_mod(&rest);
                return;
            }
            "statusline" => {
                crate::cli::cmd_statusline(&rest);
                return;
            }
            "inspect" => {
                crate::cli::cmd_inspect(&rest);
                return;
            }
            "gateway" => {
                crate::cli::gateway_cmd::cmd_gateway(&rest);
                return;
            }
            "computer" => {
                crate::cli::computer_cmd::cmd_computer(&rest);
                return;
            }
            "snapshot" => {
                crate::cli::cmd_snapshot(&rest);
                return;
            }
            "verify" => {
                if verify::looks_like_bundle_command(&rest) {
                    let code = verify::run(&rest);
                    if code != 0 {
                        std::process::exit(code);
                    }
                } else {
                    crate::cli::cmd_verify(&rest);
                }
                return;
            }
            "verify-cache" | "cache-selftest" => {
                let code = crate::cli::verify_cache_cmd::cmd_verify_cache(&rest);
                if code != 0 {
                    std::process::exit(code);
                }
                return;
            }
            "compliance" => {
                crate::cli::compliance_evidence_cmd::cmd_compliance(&rest);
                return;
            }
            "audit" => {
                match rest.first().map(String::as_str) {
                    Some("verify") if super::local_read::wants_json(&rest) => {
                        super::local_read::kinds::run("audit.verify", &rest);
                    }
                    Some("evidence") => crate::cli::audit_report::cmd_evidence(&rest[1..]),
                    Some("determinism") => crate::cli::audit_report::cmd_determinism(&rest[1..]),
                    _ => println!("{}", crate::cli::audit_report::generate_report()),
                }
                return;
            }
            "agent" => {
                if rest.first().map(String::as_str) == Some("diaries") {
                    super::local_read::engine_files::run_diaries(&rest[1..]);
                    return;
                }
                crate::cli::cmd_agent(&rest);
                return;
            }
            "archive" => {
                super::local_read::engine_files::run_archive(&rest);
                return;
            }
            "client" => {
                crate::cli::cmd_client(&rest);
                return;
            }
            "agents" => {
                crate::cli::local_read::agents::cmd(&rest);
                return;
            }
            "instructions" => {
                crate::cli::cmd_instructions(&rest);
                return;
            }
            "index" => {
                crate::cli::cmd_index(&rest);
                return;
            }
            "semantic-search" | "search-code" => {
                crate::cli::cmd_semantic_search(&rest);
                core::stats::flush();
                return;
            }
            "explore" => {
                crate::cli::explore_cmd::cmd_explore(&rest);
                core::stats::flush();
                return;
            }
            "repomap" | "repo-map" => {
                crate::cli::cmd_repomap(&rest);
                core::stats::flush();
                return;
            }
            "cep" => {
                println!("{}", core::stats::format_cep_report());
                cockpit_hint::print_footer("savings", &rest);
                return;
            }
            "cockpit" | "dashboard" => {
                cmd_dashboard(&rest);
                return;
            }
            "provider" => {
                cmd_provider(&rest);
                return;
            }
            "serve" => {
                cmd_serve(&rest);
                return;
            }
            "watch" => {
                cmd_watch(&rest);
                return;
            }
            "proxy" => {
                cmd_proxy(&rest);
                return;
            }
            "daemon" => {
                cmd_daemon(&rest);
                return;
            }
            "init" => {
                super::cmd_init(&rest);
                return;
            }
            "setup" => {
                handle_setup(&rest);
                return;
            }
            "onboard" => {
                handle_onboard(&rest);
                return;
            }
            "install" => {
                handle_install(&rest);
                return;
            }
            "bootstrap" => {
                handle_bootstrap(&rest);
                return;
            }
            "wrap" => {
                let code = crate::cli::wrap_cmd::cmd_wrap(&rest);
                if code != 0 {
                    std::process::exit(code);
                }
                return;
            }
            "unwrap" => {
                let code = crate::cli::wrap_cmd::cmd_unwrap(&rest);
                if code != 0 {
                    std::process::exit(code);
                }
                return;
            }
            "status" => {
                let code = status::run_cli(&rest);
                if code != 0 {
                    std::process::exit(code);
                }
                return;
            }
            "read" => {
                let success = super::cmd_read(&rest);
                if !success {
                    std::process::exit(1);
                }
                return;
            }
            "call" => {
                super::cmd_call(&rest);
                return;
            }
            "diff" => {
                super::cmd_diff(&rest);
                return;
            }
            "grep" => {
                super::cmd_grep(&rest);
                return;
            }
            "glob" => {
                super::cmd_glob(&rest);
                return;
            }
            "find" => {
                super::cmd_find(&rest);
                return;
            }
            "ls" => {
                super::cmd_ls(&rest);
                return;
            }
            "deps" => {
                super::cmd_deps(&rest);
                return;
            }
            "discover" => {
                super::cmd_discover(&rest);
                return;
            }
            "engine" => {
                super::cmd_engine(&rest);
                return;
            }
            "ghost" => {
                super::cmd_ghost(&rest);
                return;
            }
            "filter" => {
                super::cmd_filter(&rest);
                return;
            }
            "hotspots" => {
                super::local_read::hotspots_part::run(&rest);
                return;
            }
            "heatmap" => {
                heatmap::cmd_heatmap(&rest);
                cockpit_hint::print_footer("context?detail=heatmap", &rest);
                return;
            }
            "graph" => {
                cmd_graph(&rest);
                return;
            }
            "smells" => {
                cmd_smells(&rest);
                return;
            }
            "session" => {
                super::cmd_session_action(&rest);
                return;
            }
            "ledger" => {
                super::cmd_ledger(&rest);
                return;
            }
            "ocla" => {
                super::cmd_ocla(&rest);
                return;
            }
            "control" | "context-control" => {
                super::cmd_control(&rest);
                return;
            }
            "plan" | "context-plan" => {
                super::cmd_plan(&rest);
                return;
            }
            "compile" | "context-compile" => {
                super::cmd_compile(&rest);
                return;
            }
            "import" => {
                crate::cli::import_cmd::cmd_import(&rest);
                return;
            }
            "checkpoints" => {
                crate::cli::checkpoint_cmd::cmd_checkpoints(&rest);
                return;
            }
            "knowledge" => {
                super::cmd_knowledge(&rest);
                return;
            }
            "activity" => {
                super::local_read::activity::run(&rest);
                return;
            }
            "bus" => {
                super::local_read::bus::run_bus(&rest);
                return;
            }
            "presence" => {
                super::local_read::bus_presence::run(&rest);
                return;
            }
            "capabilities" => {
                super::local_read::capabilities::run(&rest);
                return;
            }
            "tasks" => {
                super::cmd_tasks(&rest);
                return;
            }
            "docs" => {
                crate::cli::docs_cmd::run(&rest);
                return;
            }
            "source" => {
                crate::cli::source_cmd::run(&rest);
                return;
            }
            "kit" | "kits" => {
                super::cmd_kit(&rest);
                return;
            }
            "skillify" => {
                super::cmd_skillify(&rest);
                return;
            }
            "summary" => {
                super::cmd_summary(&rest);
                return;
            }
            "overview" => {
                super::cmd_overview(&rest);
                return;
            }
            "compress" => {
                super::cmd_compress(&rest);
                return;
            }
            "wrapped" => {
                // On a terminal the recap opens in the Cockpit.
                let hint = match cockpit_hint::redirect(Some(VIEW_REPORT), &rest) {
                    cockpit_hint::Handled::Opened => return,
                    cockpit_hint::Handled::Text(hint) => hint,
                };
                eprintln!(
                    "'lean-ctx wrapped' has been removed. The recap is in the Cockpit: \
                     lean-ctx cockpit \u{2192} #report\n\
                     Exports stay in the terminal: lean-ctx gain --wrapped | --svg | --share"
                );
                cockpit_hint::print_hint(hint.as_deref());
                std::process::exit(1);
            }
            "sessions" | "session-store" => {
                super::cmd_sessions(&rest);
                return;
            }
            "benchmark" => {
                if rest.is_empty()
                    || rest.first().is_some_and(|arg| {
                        matches!(
                            arg.as_str(),
                            "--real"
                                | "--format"
                                | "--json"
                                | "--output"
                                | "-o"
                                | "--share"
                                | "--help"
                                | "-h"
                        )
                    })
                {
                    super::cmd_benchmark_real(&rest);
                } else {
                    super::cmd_benchmark(&rest);
                }
                return;
            }
            "compact" => {
                cmd_compact(&rest);
                return;
            }
            "profile" => {
                super::cmd_profile(&rest);
                return;
            }
            "tools" => {
                // `tools health` is the token-budget / rot report (#848); it is
                // distinct from tool *profiles* and routed before the forward.
                if rest.first().map(String::as_str) == Some("health") {
                    super::cmd_tools_health(&rest[1..]);
                    return;
                }
                // Canonical, unambiguous entry point for MCP *tool* profiles
                // (how many tools the agent sees). Disambiguates from
                // `lean-ctx profile`, which manages *context* profiles.
                let mut forwarded = vec!["tools".to_string()];
                forwarded.extend(rest.iter().cloned());
                super::cmd_profile(&forwarded);
                return;
            }
            "config" => {
                super::cmd_config(&rest);
                return;
            }
            "allow" => {
                super::cmd_allow(&rest);
                return;
            }
            "allow-path" => {
                super::cmd_allow_path(&rest);
                return;
            }
            "project" => {
                super::project_cmd::cmd_project(&rest);
                return;
            }
            "workspace" => {
                super::workspace_cmd::cmd_workspace(&rest);
                return;
            }
            "security" => {
                super::cmd_security(&rest);
                return;
            }
            "yolo" => {
                super::cmd_yolo(&rest);
                return;
            }
            "secure" | "lockdown" => {
                super::cmd_secure(&rest);
                return;
            }
            "trust" => {
                super::cmd_trust(&rest);
                return;
            }
            "untrust" => {
                super::cmd_untrust(&rest);
                return;
            }
            "stats" => {
                super::cmd_stats(&rest);
                return;
            }
            "introspect" => {
                super::cmd_introspect(&rest);
                return;
            }
            "cache" => {
                super::cmd_cache(&rest);
                return;
            }
            "theme" => {
                super::cmd_theme(&rest);
                return;
            }
            "tee" => {
                super::cmd_tee(&rest);
                return;
            }
            "terse" | "compression" => {
                super::cmd_compression(&rest);
                return;
            }
            "slow-log" => {
                super::cmd_slow_log(&rest);
                return;
            }
            "debug-log" => {
                super::cmd_debug_log(&rest);
                return;
            }
            // Editor focus ingress (#500): called by the VS Code extension on
            // tab change; <10ms, no daemon required.
            "editor-signal" => {
                let file = rest
                    .iter()
                    .position(|a| a == "--file")
                    .and_then(|i| rest.get(i + 1));
                if let Some(path) = file {
                    if let Err(e) = core::editor_signal::record_focus(path) {
                        eprintln!("editor-signal: {e}");
                        std::process::exit(1);
                    }
                } else {
                    eprintln!("usage: lean-ctx editor-signal --file <path>");
                    std::process::exit(2);
                }
                return;
            }
            "editor-session" => {
                handle_editor_session(&rest);
                return;
            }
            // Editor semantic bridge (VS Code/Cursor/Windsurf extension):
            // where the extension announces its loopback bridge.
            "editor-bridge" => {
                if rest.first().map(String::as_str) != Some("dir") {
                    eprintln!("usage: lean-ctx editor-bridge dir");
                    std::process::exit(2);
                }
                match lean_ctx::lsp::editor_bridge::ensure_bridge_dir() {
                    Ok(dir) => println!("{}", dir.display()),
                    Err(e) => {
                        eprintln!("editor-bridge: {e}");
                        std::process::exit(1);
                    }
                }
                return;
            }
            "update" | "--self-update" => {
                core::updater::run(&rest, &crate::setup::UpdateRefresh);
                return;
            }
            "restart" => {
                cmd_restart();
                return;
            }
            "stop" => {
                cmd_stop();
                return;
            }
            "dev-install" => {
                cmd_dev_install(&rest);
                return;
            }
            "codesign-setup" => {
                cmd_codesign_setup();
                return;
            }
            "doctor" => {
                let code = doctor::run_cli(&rest);
                app_hint::after_doctor(&rest);
                if code != 0 {
                    std::process::exit(code);
                }
                return;
            }
            "codex-protected" => {
                let code = super::cmd_codex_protected(&rest);
                if code != 0 {
                    std::process::exit(code);
                }
                return;
            }
            "harden" => {
                super::harden::run(&rest);
                return;
            }
            "export-rules" => {
                super::export_rules::run(&rest);
                return;
            }
            "completions" => {
                super::completions::run_completions(&rest);
                return;
            }
            "__complete" => {
                #[allow(non_snake_case)]
                super::completions::run___complete(&rest);
                return;
            }
            "gotchas" | "bugs" => {
                super::gotchas_cmd::cmd_gotchas(&rest);
                return;
            }
            "learn" => {
                super::cmd_learn(&rest);
                return;
            }
            "hook" => {
                hook_handlers::mark_hook_environment();
                let action = rest.first().map_or("help", std::string::String::as_str);
                // A session's hook profile (`LEAN_CTX_HOOK_PROFILE=governor`):
                // the standard actions run as the governor's.
                let action = hook_handlers::profile::effective_action(action);
                // Security admission precedes compression bypasses, runtime-env
                // capture, and the legacy fail-open watchdogs.
                if hook_handlers::handle_protected_gate(action) {
                    return;
                }
                // Hooks run inside the agent shell environment, so they can see
                // runtime/session vars (e.g. CODEX_THREAD_ID) that the long-lived
                // MCP server process never receives. Bridge them for ctx_shell (#370).
                core::agent_runtime_env::capture();
                // Gating hooks (rewrite/redirect) self-bound their work and FAIL OPEN
                // inside the handler (#1035), so they must NOT also carry the
                // force-exit watchdog (which would `exit(1)` with no decision and
                // wedge the host). The remaining hooks keep the simple zombie-guard.
                match action {
                    // Observation is loss-tolerant telemetry. It gets a shorter,
                    // successful fail-open watchdog so it can never make Codex
                    // report a PostToolUse timeout under load.
                    "observe" => {
                        hook_handlers::arm_fail_open_watchdog(hook_handlers::OBSERVE_HOOK_BUDGET);
                    }
                    // Gating hooks self-bound and fail open inside their handlers.
                    "rewrite" | "redirect" | "deny" | "vibe-pre-tool" | "rewrite-enforce"
                    | "codex-enforce" | "kiro-enforce" | "cline-enforce" | "rights" => {}
                    // The governor self-bounds at 1.5 s and fails open; the
                    // watchdog only guards a wedged receipt write afterwards.
                    "govern" => {
                        hook_handlers::arm_fail_open_watchdog(std::time::Duration::from_secs(4));
                    }
                    // Detached: no host waits for it.
                    "govern-account" => {
                        hook_handlers::arm_fail_open_watchdog(std::time::Duration::from_secs(20));
                    }
                    _ => hook_handlers::arm_watchdog(std::time::Duration::from_secs(5)),
                }
                match action {
                    "rewrite" => hook_handlers::handle_rewrite(),
                    "redirect" => hook_handlers::handle_redirect(),
                    "deny" => hook_handlers::handle_deny(),
                    "write-guard" => hook_handlers::handle_write_guard(),
                    "read-dedup" => hook_handlers::handle_read_dedup(),
                    "govern" => hook_handlers::handle_govern(),
                    "govern-account" => hook_handlers::handle_govern_account(),
                    "rewrite-enforce" => hook_handlers::handle_rewrite_enforce(),
                    "observe" => {
                        let lifecycle = external_lifecycle_guard(
                            "hook_observe",
                            None,
                            core::execution_lifecycle::ToolSurface::Hook,
                        );
                        let _ = lifecycle
                            .context()
                            .advance(core::execution_lifecycle::LifecycleStage::DispatchPrimitive);
                        hook_handlers::handle_observe();
                        let _ = lifecycle.context().skip(
                            core::execution_lifecycle::LifecycleStage::ReversiblePostProcess,
                            "hook observation has no output transform",
                        );
                        let _ = lifecycle.context().skip(
                            core::execution_lifecycle::LifecycleStage::RecordContextIr,
                            "hook observation has no Context IR intent",
                        );
                        let _ = lifecycle.context().skip(
                            core::execution_lifecycle::LifecycleStage::RecordLedger,
                            "hook observation has no ledger intent",
                        );
                        let _ = lifecycle.complete(
                            core::execution_lifecycle::CompletionObservation::tool_result(
                                0, 0, "hook", true,
                            ),
                        );
                    }
                    "post-commit" => hook_handlers::handle_post_commit(),
                    "copilot" => hook_handlers::handle_copilot(),
                    "codex-pretooluse" => hook_handlers::handle_codex_pretooluse(),
                    "codex-enforce" => hook_handlers::handle_codex_enforce(),
                    "kiro-enforce" => hook_handlers::handle_kiro_enforce(),
                    "cline-enforce" => hook_handlers::handle_cline_enforce(),
                    "codex-session-start" => hook_handlers::handle_codex_session_start(),
                    "rewrite-inline" => hook_handlers::handle_rewrite_inline(),
                    "vibe-pre-tool" => hook_handlers::handle_vibe_pre_tool(),
                    "rights" => hook_handlers::handle_rights(),
                    _ => {
                        eprintln!(
                            "Usage: lean-ctx hook <rewrite|redirect|deny|write-guard|rights|read-dedup|govern|rewrite-enforce|observe|post-commit|copilot|codex-pretooluse|codex-enforce|kiro-enforce|cline-enforce|codex-session-start|rewrite-inline|vibe-pre-tool>"
                        );
                        eprintln!(
                            "  Internal commands used by agent hooks (Claude, Cursor, Copilot, etc.)"
                        );
                        std::process::exit(1);
                    }
                }
                return;
            }
            "report-issue" | "report" => {
                // `report sign|verify --json`: the signed savings report (hc23).
                // Routed inside this arm (not a guarded arm of its own) so the
                // `--help` classification in `cmd_help` keeps one entry per arm.
                if args[1] == "report"
                    && matches!(rest.first().map(String::as_str), Some("sign" | "verify"))
                {
                    crate::cli::local_read::report_sign::run(&rest);
                } else {
                    report::run(&rest);
                }
                return;
            }
            "uninstall" => {
                // Safety: `--help`/`-h` must NEVER fall through to a real
                // uninstall (issue #476). Short-circuit before any removal.
                if rest.iter().any(|a| a == "--help" || a == "-h") {
                    uninstall::print_help();
                    return;
                }
                match uninstall::parse_args(&rest) {
                    Ok((dry_run, keep_config, keep_binary)) => {
                        if !uninstall::run(dry_run, keep_config, keep_binary) {
                            std::process::exit(1);
                        }
                    }
                    Err(e) => {
                        eprintln!("{e}");
                        std::process::exit(2);
                    }
                }
                return;
            }
            // `raw` is the primary name; `bypass` is kept as a back-compat alias.
            // The old "bypass" wording read to a model like a *security* bypass,
            // but this only skips compression — the shell allowlist and path jail
            // still apply (GH security audit, finding 5).
            "raw" | "bypass" => handle_raw(&args, &rest),
            "safety-levels" | "safety" => {
                println!("{}", core::compression_safety::format_safety_table());
                return;
            }
            "cheat" | "cheatsheet" | "cheat-sheet" => {
                super::cmd_cheatsheet();
                return;
            }
            "telemetry" => {
                super::telemetry_cmd::cmd_telemetry(&rest);
                return;
            }
            "cloud" => {
                super::cloud_cmd::cmd_cloud(&rest);
                return;
            }
            "run" => {
                super::run_cmd::cmd_run(&rest);
                return;
            }
            "models" => {
                super::models_cmd::cmd_models(&rest);
                return;
            }
            "upgrade" => {
                super::gotchas_cmd::cmd_upgrade(&rest);
                return;
            }
            "--version" | "-V" => {
                if super::local_read::wants_json(&rest) {
                    println!("{}", core::integrity::version_json());
                } else {
                    println!("{}", core::integrity::origin_line());
                }
                return;
            }
            "help" => {
                let want_all = rest
                    .iter()
                    .any(|a| matches!(a.as_str(), "all" | "full" | "--all" | "-a"));
                if want_all {
                    print_help();
                } else {
                    print_help_concise();
                }
                return;
            }
            "--help" | "-h" => {
                if rest
                    .iter()
                    .any(|a| matches!(a.as_str(), "all" | "full" | "--all" | "-a"))
                {
                    print_help();
                } else {
                    print_help_concise();
                }
                return;
            }
            "mcp" => {}
            _ => {
                let unknown = &args[1];
                eprintln!("lean-ctx: unknown command '{unknown}'");
                if let Some(suggestion) = suggest::closest_command(unknown) {
                    eprintln!("       did you mean '{suggestion}'?");
                }
                eprintln!("       run 'lean-ctx help' for the full command list");
                std::process::exit(1);
            }
        }
    }

    // Bare `lean-ctx` on an interactive terminal: a human almost certainly did
    // not mean to start a silent stdio MCP server, so print the quickstart.
    //
    // #1595: the TTY test alone is not a safe *stop* condition. An MCP client
    // that spawns the server under a PTY (Devin, several containerized agent
    // runners, anything driving the child through `script`/`expect`) hands it a
    // terminal on stdin and is then answered with the quickstart instead of a
    // server — the connection simply never comes up, with no error to see.
    // A TTY tells us a human *might* be watching; it never tells us a client is
    // not. So the guidance goes to stderr, which MCP clients log rather than
    // parse, and the server starts either way: the human reads what is going on
    // and presses Ctrl-C, the client completes its handshake on stdout.
    if args.len() == 1 && lean_ctx::core::host_env::stdin_is_terminal() {
        eprint!("{}", quickstart_text());
    }

    let served = run_mcp_server();
    // Q13: the server ends in order — its client closed the connection. The
    // spawn helper is told, so it ends nothing: a shell command still running
    // is left as it always was at a normal stop. Every other end of this
    // process (a kill, a crash, the parent watchdog) closes the helper's
    // socket without this message, and the helper then ends what it holds.
    #[cfg(unix)]
    shell::containment::shutdown_spawn_helper();
    if let Err(e) = served {
        tracing::error!("lean-ctx: {e}");
        std::process::exit(1);
    }
}

fn handle_editor_session(args: &[String]) {
    let value_for = |flag: &str| {
        args.iter()
            .position(|argument| argument == flag)
            .and_then(|index| args.get(index + 1))
    };
    let fields = (
        value_for("--event"),
        value_for("--source"),
        value_for("--workspace"),
        value_for("--session-id"),
    );
    let (Some(event), Some(source), Some(workspace), Some(session_id)) = fields else {
        eprintln!(
            "usage: lean-ctx editor-session --event <open|heartbeat|close> \
             --source <editor> --workspace <path> --session-id <id>"
        );
        std::process::exit(2);
    };

    if let Err(error) = lean_ctx::core::agents::AgentRegistry::record_logical_session_presence(
        event, source, workspace, session_id,
    ) {
        eprintln!("editor-session: {error}");
        std::process::exit(1);
    }
}

/// Long-lived server entry points keep Rust's default ignored SIGPIPE: they
/// must survive peers closing sockets/pipes early. Bare `lean-ctx` counts as
/// a server because MCP clients spawn the binary without a subcommand.
/// `gain --web` / `gain --live` open a Cockpit view and start its server
/// when none runs.
fn is_server_mode(args: &[String]) -> bool {
    args.len() == 1
        || args.get(1).is_some_and(|a| {
            matches!(
                a.as_str(),
                "mcp"
                    | "daemon"
                    | "proxy"
                    | "serve"
                    | "watch"
                    | "cockpit"
                    | "dashboard"
                    | "gateway"
            ) || (a == "gain" && args[2..].iter().any(|f| f == "--web" || f == "--live"))
        })
}

/// Extract `KEY=VALUE` prefixes from a command string and promote lean-ctx run-control
/// variables (`LEAN_CTX_DISABLED`, `LEAN_CTX_RAW`, …) into the process environment.
/// Returns the remaining command string without the extracted prefixes.
///
/// Only `LEAN_CTX_*` variables are set in the process env — arbitrary user vars like `FOO=bar`
/// are left for the child shell to handle.
fn extract_and_apply_env_prefix(cmd: &str) -> String {
    let mut rest = cmd.trim_start();
    let mut last_rest = rest;

    loop {
        if let Some(eq_pos) = rest.find('=') {
            let key = &rest[..eq_pos];
            if !key.is_empty()
                && key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                let after_eq = &rest[eq_pos + 1..];
                if let Some(space_pos) = after_eq.find(' ') {
                    let value = &after_eq[..space_pos];
                    // Only the run-control keys: the shell security mode, the
                    // allowlist or the config directory set here would loosen
                    // the gate this very process applies next.
                    if lean_ctx_shell_policy::LEAN_CTX_RUN_CONTROL_ENV.contains(&key) {
                        // SAFETY: runs before tokio runtime spawns threads.
                        unsafe { std::env::set_var(key, value) };
                    }
                    rest = after_eq[space_pos..].trim_start();
                    last_rest = rest;
                    continue;
                }
            }
        }
        break;
    }

    last_rest.to_string()
}

fn handle_exec(args: &[String], rest: &[String]) -> ! {
    // The hook puts the time limit of the host's tool call first (#2376).
    let timeout = rest.first().and_then(|a| shell::call_timeout_arg(a));
    if let Some(ms) = timeout {
        shell::set_call_timeout_ms(ms);
    }
    let skip = usize::from(timeout.is_some());
    let raw = rest.get(skip).is_some_and(|a| a == "--raw");
    let cmd_args = &args[2 + skip + usize::from(raw)..];
    let command = if cmd_args.len() == 1 {
        cmd_args[0].clone()
    } else {
        shell::join_command(cmd_args)
    };
    // Extract LEAN_CTX_* env-var prefixes from the command string and set them in process env
    // so should_pass_through() / is_disabled() can see them. The child shell still gets the full
    // original command. (#1321)
    let _stripped_command = extract_and_apply_env_prefix(&command);
    // The `lean-ctx -c` wrapper runs inside the agent shell, which carries
    // runtime/session vars the MCP server never sees. Bridge them so ctx_shell
    // can forward them too (#370).
    core::agent_runtime_env::capture();
    if lean_ctx::shell::reentry::should_pass_through() {
        passthrough(&command);
    }
    if raw {
        core::runtime_flags::enable_raw();
    } else {
        core::runtime_flags::enable_compress();
    }
    let code = execute_cli_shell("exec", &command, None, false)
        .map_or_else(|code| code, |(observation, _)| observation.exit_code);
    std::process::exit(code);
}

fn handle_track(args: &[String]) -> ! {
    let cmd_args = &args[2..];
    let command = shell::join_command(cmd_args);
    let is_passthrough = lean_ctx::shell::reentry::should_pass_through();
    if cmd_args.len() <= 1 && is_passthrough {
        passthrough(cmd_args.first().map_or("", String::as_str));
    }
    let (command, argv) = if cmd_args.len() > 1 {
        (command.as_str(), Some(cmd_args))
    } else {
        (cmd_args.first().map_or("", String::as_str), None)
    };
    let code = execute_cli_shell("track", command, argv, is_passthrough)
        .map_or_else(|code| code, |(observation, _)| observation.exit_code);
    std::process::exit(code);
}

fn execute_cli_shell(
    name: &str,
    command: &str,
    argv: Option<&[String]>,
    is_passthrough: bool,
) -> Result<
    (
        shell::ShellDispatchObservation,
        Option<core::execution_lifecycle::LifecycleGuard<'static>>,
    ),
    i32,
> {
    let prepared = match argv {
        Some(args) => shell::prepare_exec_argv(args),
        None => shell::prepare_exec(command),
    }?;
    let lifecycle = (!is_passthrough).then(|| {
        external_lifecycle_guard(
            name,
            Some(command),
            core::execution_lifecycle::ToolSurface::Cli,
        )
    });
    if let Some(guard) = &lifecycle {
        let _ = guard
            .context()
            .advance(core::execution_lifecycle::LifecycleStage::DispatchPrimitive);
    }
    let observation = shell::execute_prepared(prepared);
    if let Some(guard) = &lifecycle {
        use core::execution_lifecycle::LifecycleStage;
        for stage in [
            LifecycleStage::ReversiblePostProcess,
            LifecycleStage::RecordContextIr,
            LifecycleStage::RecordLedger,
            LifecycleStage::RecordEvidence,
        ] {
            let _ = guard
                .context()
                .skip(stage, "CLI shell adapter has no artifact observation");
        }
        let _ = guard.complete(cli_shell_completion(observation.exit_code));
    }
    Ok((observation, lifecycle))
}

fn cli_shell_completion(code: i32) -> core::execution_lifecycle::CompletionObservation {
    let mut observation =
        core::execution_lifecycle::CompletionObservation::tool_result(0, 0, "cli-shell", code == 0);
    "local".clone_into(&mut observation.provider);
    observation.outcome_signals.clear();
    observation
}

#[cfg(all(test, unix))]
#[path = "cli_shell_admission_tests.rs"]
mod cli_shell_admission_tests;

pub(super) fn external_lifecycle_guard(
    tool_name: &str,
    query: Option<&str>,
    surface: core::execution_lifecycle::ToolSurface,
) -> core::execution_lifecycle::LifecycleGuard<'static> {
    let session_id = std::env::var("CODEX_THREAD_ID")
        .or_else(|_| std::env::var("CLAUDE_SESSION_ID"))
        .unwrap_or_else(|_| format!("cli-{}", std::process::id()));
    let project_root = std::env::current_dir()
        .ok()
        .map(|path| path.to_string_lossy().into_owned());
    let lifecycle = core::execution_lifecycle::ExecutionLifecycle::global();
    let context = lifecycle.begin(
        core::execution_lifecycle::ToolRequest {
            tool_name: tool_name.to_owned(),
            query: query.map(str::to_owned),
            session_id,
            agent_id: "cli".to_owned(),
            surface,
            idempotency_key: None,
        },
        core::execution_lifecycle::RuntimeContext {
            client_name: Some("lean-ctx-cli".to_owned()),
            project_root,
        },
        core::execution_lifecycle::ProductEntitlements::default(),
    );
    core::execution_lifecycle::LifecycleGuard::new(lifecycle, context)
}

fn handle_raw(args: &[String], rest: &[String]) -> ! {
    if rest.is_empty() {
        eprintln!("Usage: lean-ctx raw \"command\"");
        eprintln!(
            "Runs the command with output passed through unchanged (no compression). \
             The shell allowlist still applies."
        );
        std::process::exit(1);
    }
    let command = if rest.len() == 1 {
        rest[0].clone()
    } else {
        shell::join_command(&args[2..])
    };
    core::runtime_flags::enable_raw();
    let code = shell::exec(&command);
    std::process::exit(code);
}

/// Restore the default SIGPIPE disposition for short-lived CLI invocations.
///
/// Rust's runtime ignores SIGPIPE process-wide, so `lean-ctx doctor | head`
/// made `println!` panic with BrokenPipe; the LineWriter flush in stdout's
/// Drop then panicked again *during unwinding*, which aborts — the SIGABRT
/// (exit 134) of upstream #378 / GL#436. Real CLIs (cat, grep, rg) terminate
/// silently with exit 141 instead; SIG_DFL gives us exactly that. Children
/// spawned via std::process::Command are unaffected either way (std resets
/// their SIGPIPE disposition since Rust 1.65).
#[cfg(unix)]
fn restore_sigpipe_default() {
    // SAFETY: signal(2) with SIG_DFL has no preconditions and is called once
    // during single-threaded startup, before any I/O.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn restore_sigpipe_default() {}

/// Run the command raw in the user's shell. Pass-through only skips lean-ctx
/// compression; the allowlist is a security boundary and applies exactly as on
/// the compress path. An agent process can inherit `LEAN_CTX_WRAPPED` from a
/// wrapped parent, so every Bash-hook rewrite to `lean-ctx -c` landed here and
/// ran unchecked (GH #2004, a regression of the #1408 fix).
fn passthrough(command: &str) -> ! {
    if let Some(code) = shell::exec::allowlist_gate(command) {
        std::process::exit(code);
    }
    let status = passthrough_command(command)
        .status()
        .map_or(127, shell::exit_status::exit_code);
    std::process::exit(status);
}

/// The shell child a passthrough runs `command` in, with the same
/// environment cleanup as every other command lean-ctx runs: no startup file
/// (`BASH_ENV`, `ENV`) and none of the variables tools read extra options
/// or startup commands from.
fn passthrough_command(command: &str) -> std::process::Command {
    let (shell, flag) = shell::shell_and_flag();
    let mut cmd = std::process::Command::new(&shell);
    cmd.arg(&flag).arg(command);
    shell::reentry::mark_child(&mut cmd);
    shell::platform::apply_utf8_locale(&mut cmd);
    shell::platform::apply_profile_free_env(&mut cmd);
    cmd
}

pub(super) fn run_async<F: std::future::Future>(future: F) -> F::Output {
    // A failed runtime build (e.g. exhausted FDs) must not abort with a panic
    // backtrace the user can't act on — report it plainly and exit.
    match tokio::runtime::Runtime::new() {
        Ok(rt) => rt.block_on(future),
        Err(e) => {
            eprintln!("lean-ctx: failed to create async runtime: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod env_prefix_tests;
