// SPDX-License-Identifier: Apache-2.0
use std::path::Path;

use super::super::{
    HookMode, hybrid_rules_content, mcp_server_quiet_mode, replace_rules_content,
    resolve_hook_command_binary, write_file,
};
use super::claude::{is_lean_ctx_command_for, lean_ctx_action_token, strip_lean_ctx_hooks};
use super::governor_hosts::{event_array, hooks_object};
use super::shared::{
    read_agent_json_config, report_unreadable_agent_config, save_agent_json_config,
};

pub(crate) fn install_qoder_runtime_hook_with_mode(mode: HookMode) {
    install_qoder_hook();

    if mode == HookMode::Replace {
        install_qoder_deny_hook();
    }
}

pub(crate) fn install_qoder_hook_with_mode(mode: HookMode) {
    match mode {
        HookMode::Replace => {
            install_qoder_hook();
            install_qoder_deny_hook();
            install_qoder_hybrid_rules(mode);
        }
        HookMode::Hybrid => {
            install_qoder_hook();
            install_qoder_hybrid_rules(mode);
        }
        HookMode::Mcp => {
            install_qoder_hook();
        }
    }
}

pub(crate) fn install_qoder_hook() {
    let Some(home) = lean_ctx::core::home::resolve_home_dir() else {
        tracing::error!("Cannot resolve home directory");
        return;
    };
    let settings_path = home.join(".qoder").join("settings.json");
    install_qoder_hook_config_at("Qoder", &settings_path);
}

fn install_qoder_deny_hook() {
    let Some(home) = lean_ctx::core::home::resolve_home_dir() else {
        return;
    };
    let settings_path = home.join(".qoder").join("settings.json");
    let deny_cmd = crate::hooks::hook_shell_command(&resolve_hook_command_binary(), "deny");

    let before = match read_agent_json_config(&settings_path, "qoder") {
        Ok(before) => before,
        Err(error) => return report_unreadable_agent_config("Qoder", &error),
    };
    let mut root = before.clone();
    if let Some(hooks) = hooks_object(&mut root) {
        ensure_own_group(hooks, "Read|Grep|Glob", &deny_cmd, 10);
    }
    let saved = save_agent_json_config("Qoder", "qoder", &settings_path, &before, &root);
    if saved == Some(true) && !mcp_server_quiet_mode() {
        eprintln!("  \x1b[32m✓\x1b[0m Qoder deny hook installed (Replace mode)");
    }
}

/// Makes `command` one `PreToolUse` group of its own. Any other LeanCTX hook for
/// the same action goes; the user's groups, and their hooks beside ours, stay.
fn ensure_own_group(
    hooks: &mut serde_json::Map<String, serde_json::Value>,
    matcher: &str,
    command: &str,
    timeout: u64,
) {
    let action = lean_ctx_action_token(command);
    let desired = serde_json::json!({
        "matcher": matcher,
        "hooks": [{ "type": "command", "command": command, "timeout": timeout }]
    });
    let entries = event_array(hooks, "PreToolUse");
    let own = entries
        .iter()
        .filter_map(|group| group.get("hooks").and_then(|h| h.as_array()))
        .flatten()
        .filter(|hook| is_lean_ctx_command_for(hook, action))
        .count();
    if own == 1 && entries.contains(&desired) {
        return;
    }
    strip_lean_ctx_hooks(entries, action);
    entries.push(desired);
}

fn install_qoder_hook_config_at(name: &str, settings_path: &Path) -> bool {
    let command = crate::hooks::hook_shell_command(&resolve_hook_command_binary(), "rewrite");
    let before = match read_agent_json_config(settings_path, "qoder") {
        Ok(before) => before,
        Err(error) => {
            report_unreadable_agent_config(name, &error);
            return false;
        }
    };
    let mut root = before.clone();
    upsert_qoder_hook_config(&mut root, &command);
    let changed =
        save_agent_json_config(name, "qoder", settings_path, &before, &root).unwrap_or(false);
    if changed && !mcp_server_quiet_mode() {
        eprintln!("Installed {name} hooks at {}", settings_path.display());
    }
    changed
}

fn upsert_qoder_hook_config(root: &mut serde_json::Value, rewrite_cmd: &str) -> bool {
    let original = root.clone();
    if let Some(hooks) = hooks_object(root) {
        ensure_own_group(hooks, "Bash", rewrite_cmd, 60);
    }
    *root != original
}

fn install_qoder_hybrid_rules(mode: HookMode) {
    let home = lean_ctx::core::home::resolve_home_dir().unwrap_or_default();
    let rules_dir = home.join(".qoder").join("rules");
    let _ = std::fs::create_dir_all(&rules_dir);
    let rules_path = rules_dir.join("lean-ctx.md");

    let content = match mode {
        HookMode::Replace => replace_rules_content(),
        HookMode::Hybrid => hybrid_rules_content(),
        HookMode::Mcp => return,
    };

    write_file(&rules_path, &content);

    let mode_name = match mode {
        HookMode::Hybrid => "hybrid",
        HookMode::Replace => "replace",
        HookMode::Mcp => "mcp",
    };
    eprintln!(
        "  \x1b[32m✓\x1b[0m Qoder rules installed in {mode_name} mode at {}",
        rules_path.display()
    );
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn qoder_hook_config_preserves_custom_hooks_and_upserts_rewrite() {
        let mut root = json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [{ "type": "command", "command": "echo keep-me", "timeout": 5 }]
                    },
                    {
                        "matcher": "Bash",
                        "hooks": [{ "type": "command", "command": "lean-ctx hook rewrite", "timeout": 60 }]
                    }
                ],
                "Stop": [
                    {
                        "hooks": [{ "type": "command", "command": "echo stop", "timeout": 5 }]
                    }
                ]
            }
        });

        let changed = super::upsert_qoder_hook_config(&mut root, "/c/bin/lean-ctx hook rewrite");
        assert!(changed);

        let pre_tool_use = root["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre_tool_use.len(), 2);
        assert_eq!(pre_tool_use[0]["hooks"][0]["command"], "echo keep-me");
        assert_eq!(
            pre_tool_use[1]["hooks"][0]["command"],
            "/c/bin/lean-ctx hook rewrite"
        );
        assert_eq!(root["hooks"]["Stop"][0]["hooks"][0]["command"], "echo stop");
    }

    #[test]
    fn qoder_hook_config_creates_fresh_pretooluse_group() {
        let mut root = json!({});
        let changed = super::upsert_qoder_hook_config(&mut root, "lean-ctx hook rewrite");
        assert!(changed);

        assert_eq!(root["hooks"]["PreToolUse"][0]["matcher"], "Bash");
        assert_eq!(
            root["hooks"]["PreToolUse"][0]["hooks"][0],
            json!({ "type": "command", "command": "lean-ctx hook rewrite", "timeout": 60 })
        );
    }
}
