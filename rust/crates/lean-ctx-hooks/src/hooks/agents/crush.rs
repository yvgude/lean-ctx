// SPDX-License-Identifier: Apache-2.0
use super::super::{HookMode, hybrid_rules_content, replace_rules_content, resolve_binary_path};
use super::shared::{
    read_agent_json_config, read_agent_text_config, report_unreadable_agent_config,
    write_agent_config, write_agent_json_config,
};

pub(crate) fn install_crush_hook() {
    // #281: only the MCP-server entry is gated; `install_crush_hook_with_mode`
    // still installs the hybrid rules for MCP-disabled setups.
    if !super::super::should_register_mcp() {
        return;
    }
    let binary = resolve_binary_path();
    let home = lean_ctx::core::home::resolve_home_dir().unwrap_or_default();
    let config_path = home.join(".config/crush/crush.json");
    let display_path = "~/.config/crush/crush.json";

    let desired = serde_json::json!({
        "type": "stdio",
        "command": binary,
        "env": super::super::mcp_server_env_json()
    });

    let result = read_agent_json_config(&config_path, "crush").and_then(|before| {
        let mut json = before.clone();
        if !json["mcp"].is_object() {
            json["mcp"] = serde_json::json!({});
        }
        json["mcp"]["lean-ctx"] = desired;
        write_agent_json_config(&config_path, "crush", &before, &json)
    });
    match result {
        Ok(true) => eprintln!("  \x1b[32m✓\x1b[0m Crush MCP configured at {display_path}"),
        Ok(false) => eprintln!("Crush MCP already configured at {display_path}"),
        Err(error) => report_unreadable_agent_config("Crush", &error),
    }
}

pub(crate) fn install_crush_hook_with_mode(mode: HookMode) {
    match mode {
        HookMode::Hybrid | HookMode::Replace => {
            install_crush_hook();
            install_crush_hybrid_rules(mode);
        }
        HookMode::Mcp => {
            install_crush_hook();
        }
    }
}

fn install_crush_hybrid_rules(mode: HookMode) {
    let home = lean_ctx::core::home::resolve_home_dir().unwrap_or_default();
    let rules_dir = home.join(".config/crush/rules");
    let _ = std::fs::create_dir_all(&rules_dir);
    let rules_path = rules_dir.join("lean-ctx.md");

    let content = match mode {
        HookMode::Replace => replace_rules_content(),
        HookMode::Hybrid => hybrid_rules_content(),
        HookMode::Mcp => return,
    };

    let written = read_agent_text_config(&rules_path)
        .and_then(|existing| write_agent_config(&rules_path, &existing, &content));
    if let Err(error) = written {
        report_unreadable_agent_config("Crush", &error);
        return;
    }

    let mode_name = match mode {
        HookMode::Hybrid => "hybrid",
        HookMode::Replace => "replace",
        HookMode::Mcp => "mcp",
    };
    eprintln!(
        "  \x1b[32m✓\x1b[0m Crush rules installed in {mode_name} mode at {}",
        rules_path.display()
    );
}
