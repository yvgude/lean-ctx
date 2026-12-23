// SPDX-License-Identifier: Apache-2.0
use super::super::{install_mcp_json_agent, mcp_server_quiet_mode, resolve_hook_command_binary};
use super::governor_hosts::{event_array, hooks_object};
use super::shared::{
    is_own_hook_command, prepare_project_rules_path, read_agent_json_config,
    report_unreadable_agent_config, save_agent_json_config, write_project_rules,
};

pub(crate) fn install_windsurf_rules(global: bool) {
    let home = lean_ctx::core::home::resolve_home_dir().unwrap_or_default();

    // hooks.json + MCP config are always global (they live in ~/.codeium/windsurf/)
    if global {
        let config_path = home
            .join(".codeium")
            .join("windsurf")
            .join("mcp_config.json");
        install_mcp_json_agent(
            "Windsurf",
            "~/.codeium/windsurf/mcp_config.json",
            &config_path,
        );
    }
    install_windsurf_hooks(&home);

    let Some(rules_path) = prepare_project_rules_path(global, ".windsurfrules") else {
        return;
    };

    let rules = lean_ctx::core::agent_templates::WINDSURF_RULES;
    if write_project_rules("Windsurf", &rules_path, rules) && !mcp_server_quiet_mode() {
        eprintln!("Installed .windsurfrules in current project.");
    }
}

pub(crate) fn install_windsurf_hooks(home: &std::path::Path) {
    let hooks_json = home.join(".codeium").join("windsurf").join("hooks.json");
    let binary = resolve_hook_command_binary();
    let observe_cmd = crate::hooks::hook_shell_command(&binary, "observe");
    let rewrite_cmd = crate::hooks::hook_shell_command(&binary, "rewrite");
    let redirect_cmd = crate::hooks::hook_shell_command(&binary, "redirect");

    let before = match read_agent_json_config(&hooks_json, "windsurf") {
        Ok(before) => before,
        Err(error) => return report_unreadable_agent_config("Windsurf", &error),
    };
    let mut root = before.clone();
    let Some(hooks_obj) = hooks_object(&mut root) else {
        return;
    };

    ensure_windsurf_hook_entry(hooks_obj, "pre_mcp_tool_use", &rewrite_cmd, "hook rewrite");
    ensure_windsurf_hook_entry(
        hooks_obj,
        "pre_mcp_tool_use",
        &redirect_cmd,
        "hook redirect",
    );

    let observe_events = [
        "post_mcp_tool_use",
        "post_run_command",
        "post_cascade_response",
        "pre_user_prompt",
    ];

    for event in observe_events {
        ensure_windsurf_hook_entry(hooks_obj, event, &observe_cmd, "hook observe");
    }

    let saved = save_agent_json_config("Windsurf", "windsurf", &hooks_json, &before, &root);
    if saved.is_some() && !mcp_server_quiet_mode() {
        eprintln!("Installed Windsurf hooks at {}", hooks_json.display());
    }
}

fn ensure_windsurf_hook_entry(
    hooks_obj: &mut serde_json::Map<String, serde_json::Value>,
    event: &str,
    command: &str,
    marker: &str,
) {
    let arr = hooks_obj
        .entry(event.to_string())
        .or_insert_with(|| serde_json::json!([]));
    if !arr.is_array() {
        *arr = serde_json::json!([]);
    }
    let Some(entries) = arr.as_array_mut() else {
        return;
    };
    let already = entries.iter().any(|e| {
        e.get("command")
            .and_then(|c| c.as_str())
            .is_some_and(|c| c.contains(marker))
    });
    if !already {
        entries.push(serde_json::json!({ "command": command }));
    }
}

/// Install deny hook for Windsurf in Replace mode. Adds a `hook deny` entry
/// to `pre_mcp_tool_use` that blocks native Read/Grep/Shell.
pub(crate) fn install_windsurf_deny_hook(home: &std::path::Path) {
    let hooks_json = home.join(".codeium").join("windsurf").join("hooks.json");
    let binary = resolve_hook_command_binary();
    let deny_cmd = crate::hooks::hook_shell_command(&binary, "deny");

    let before = match read_agent_json_config(&hooks_json, "windsurf") {
        Ok(before) => before,
        Err(error) => return report_unreadable_agent_config("Windsurf", &error),
    };
    let mut root = before.clone();
    let Some(hooks_obj) = hooks_object(&mut root) else {
        return;
    };

    // Replace the redirect hook with deny
    let entries = event_array(hooks_obj, "pre_mcp_tool_use");
    let command_of = |entry: &serde_json::Value| {
        entry
            .get("command")
            .and_then(|c| c.as_str())
            .unwrap_or_default()
            .to_string()
    };
    entries.retain(|e| {
        let command = command_of(e);
        !(is_own_hook_command(&command, &["hook redirect"])
            || command.contains("hook redirect") && crate::hooks::is_split_hook_command(&command))
    });
    if !entries.iter().any(|e| command_of(e).contains("hook deny")) {
        entries.push(serde_json::json!({ "command": deny_cmd }));
    }

    let saved = save_agent_json_config("Windsurf", "windsurf", &hooks_json, &before, &root);
    if saved.is_some() && !mcp_server_quiet_mode() {
        eprintln!("  \x1b[32m✓\x1b[0m Windsurf deny hook installed (Replace mode)");
    }
}

/// Called by the hook mode dispatcher for Windsurf in Replace mode.
pub(crate) fn install_windsurf_hooks_replace(home: &std::path::Path) {
    install_windsurf_hooks(home);
    install_windsurf_deny_hook(home);
}

#[cfg(test)]
mod tests {
    use super::*;

    // An unparseable hooks.json was replaced with `{}` plus the lean-ctx
    // hooks, dropping the user's own hooks. Both writers now refuse it and
    // leave it byte-identical.
    #[test]
    fn unparseable_hooks_json_is_refused_and_left_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let hooks_json = tmp
            .path()
            .join(".codeium")
            .join("windsurf")
            .join("hooks.json");
        std::fs::create_dir_all(hooks_json.parent().unwrap()).unwrap();
        let broken = "{\"hooks\": {\"pre_user_prompt\": [\n";
        std::fs::write(&hooks_json, broken).unwrap();

        install_windsurf_hooks_replace(tmp.path());

        assert_eq!(std::fs::read_to_string(&hooks_json).unwrap(), broken);
        let error = read_agent_json_config(&hooks_json, "windsurf").unwrap_err();
        assert!(error.contains("hooks.json is not valid JSON"), "{error}");
        assert!(error.contains("lean-ctx init --agent windsurf"), "{error}");
    }
}
