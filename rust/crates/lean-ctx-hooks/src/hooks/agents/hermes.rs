// SPDX-License-Identifier: Apache-2.0
use super::super::{HookMode, install_project_rules, resolve_binary_path};
use super::shared::{report_unreadable_agent_config, upsert_marked_block};

const HERMES_BLOCK_START: &str = "<!-- lean-ctx -->";
const HERMES_BLOCK_END: &str = "<!-- /lean-ctx -->";

/// Hermes-specific extras after the canonical block. Only publicly advertised
/// tools (the old text named the deprecated `ctx_semantic_search` and hidden
/// `ctx_agent` actions); `ctx_search` covers semantic/symbol lookup.
pub const HERMES_TOOL_EXTRAS: &str = "Also available: ctx_compose, ctx_preload, ctx_dedup, \
     ctx_compress, ctx_session, ctx_knowledge, ctx_search(action=semantic|symbol).\n";

fn hermes_marked_block(mode: HookMode) -> String {
    let body = if mode == HookMode::Replace {
        hermes_replace_rules_content()
    } else {
        hermes_rules_content()
    };
    format!("{HERMES_BLOCK_START}\n{body}{HERMES_BLOCK_END}")
}

/// Produce Hermes rules content: canonical shared rules followed by
/// Hermes-specific extras (available tools, multi-agent notes).
/// The canonical section uses markers so the injection layer can update it;
/// Hermes extras sit after END_MARK and are preserved as user content.
pub(super) fn hermes_rules_content() -> String {
    let cfg = lean_ctx::core::config::Config::load();
    let profile = lean_ctx::core::tool_profiles::ToolProfile::from_config(&cfg);
    let base = lean_ctx::core::rules_canonical::render(
        cfg.shadow_mode,
        lean_ctx::core::rules_canonical::Wrapper::Shared,
        lean_ctx::core::config::CompressionLevel::Off,
        &profile,
    );
    format!(
        "{base}\n\
         {HERMES_TOOL_EXTRAS}"
    )
}

pub(crate) fn install_hermes_hook_with_mode(global: bool, mode: HookMode) {
    let Some(home) = lean_ctx::core::home::resolve_home_dir() else {
        tracing::error!("Cannot resolve home directory");
        return;
    };

    let binary = resolve_binary_path();
    let config_path = home.join(".hermes/config.yaml");
    let target = lean_ctx::core::editor_registry::EditorTarget {
        name: "Hermes Agent",
        agent_key: "hermes".to_string(),
        config_path: config_path.clone(),
        detect_path: home.join(".hermes"),
        config_type: lean_ctx::core::editor_registry::ConfigType::HermesYaml,
    };

    // #281: honor `[setup] auto_update_mcp = false` — skip the Hermes MCP server
    // entry under lock-down; the rules below still install.
    let update_mcp = lean_ctx::core::config::Config::load()
        .setup
        .should_update_mcp();
    match mode {
        HookMode::Mcp | HookMode::Hybrid | HookMode::Replace if update_mcp => {
            match lean_ctx::core::editor_registry::write_config_with_options(
                &target,
                &binary,
                lean_ctx::core::editor_registry::WriteOptions {
                    overwrite_invalid: true,
                },
            ) {
                Ok(res) => match res.action {
                    lean_ctx::core::editor_registry::WriteAction::Created => {
                        eprintln!(
                            "  \x1b[32m✓\x1b[0m Hermes Agent MCP configured at ~/.hermes/config.yaml"
                        );
                    }
                    lean_ctx::core::editor_registry::WriteAction::Updated => {
                        eprintln!(
                            "  \x1b[32m✓\x1b[0m Hermes Agent MCP updated at ~/.hermes/config.yaml"
                        );
                    }
                    lean_ctx::core::editor_registry::WriteAction::Already => {
                        eprintln!("  Hermes Agent MCP already configured at ~/.hermes/config.yaml");
                    }
                },
                Err(e) => {
                    let error = format!("{}: {e}", config_path.display());
                    report_unreadable_agent_config("Hermes Agent", &error);
                }
            }
        }
        _ => {}
    }

    let scope = lean_ctx::core::config::Config::load().rules_scope_effective();

    match scope {
        lean_ctx::core::config::RulesScope::Global => {
            install_hermes_rules(&home, mode);
        }
        lean_ctx::core::config::RulesScope::Project => {
            if !global {
                install_project_hermes_rules(mode);
                install_project_rules();
            }
        }
        lean_ctx::core::config::RulesScope::Both => {
            if global {
                install_hermes_rules(&home, mode);
            } else {
                install_hermes_rules(&home, mode);
                install_project_hermes_rules(mode);
                install_project_rules();
            }
        }
    }
}

fn install_hermes_rules(home: &std::path::Path, mode: HookMode) {
    let rules_path = home.join(".hermes/HERMES.md");
    let block = hermes_marked_block(mode);
    write_hermes_rules(&rules_path, &block, "lean-ctx rules in ~/.hermes/HERMES.md");
}

fn write_hermes_rules(path: &std::path::Path, block: &str, label: &str) {
    match upsert_marked_block(path, HERMES_BLOCK_START, HERMES_BLOCK_END, block) {
        Ok(true) => eprintln!("  Installed {label}"),
        Ok(false) => {}
        Err(error) => report_unreadable_agent_config("Hermes Agent", &error),
    }
}

fn hermes_replace_rules_content() -> String {
    let cfg = lean_ctx::core::config::Config::load();
    let profile = lean_ctx::core::tool_profiles::ToolProfile::from_config(&cfg);
    let base = lean_ctx::core::rules_canonical::render(
        cfg.shadow_mode,
        lean_ctx::core::rules_canonical::Wrapper::Shared,
        lean_ctx::core::config::CompressionLevel::Off,
        &profile,
    );
    format!(
        "{base}\n\
         ## Replace Mode — native tools denied\n\
         Native Read/Grep/Glob/Bash are denied. Use ONLY ctx_* MCP tools.\n\
         {HERMES_TOOL_EXTRAS}"
    )
}

fn install_project_hermes_rules(mode: HookMode) {
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    let rules_path = cwd.join(".hermes.md");
    let block = hermes_marked_block(mode);
    write_hermes_rules(&rules_path, &block, "lean-ctx rules in .hermes.md");
}
