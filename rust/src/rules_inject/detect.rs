//! Tool detection: is the agent actually installed on this machine?

use std::path::PathBuf;

use super::RulesTarget;

pub(super) fn is_tool_detected(target: &RulesTarget, home: &std::path::Path) -> bool {
    match target.name {
        "Claude Code" => {
            if command_exists("claude") {
                return true;
            }
            let state_dir = crate::core::editor_registry::claude_state_dir(home);
            crate::core::editor_registry::claude_mcp_json_path(home).exists() || state_dir.exists()
        }
        "CodeBuddy" => {
            if command_exists("codebuddy") {
                return true;
            }
            let state_dir = crate::core::editor_registry::codebuddy_state_dir(home);
            crate::core::editor_registry::codebuddy_mcp_json_path(home).exists()
                || state_dir.exists()
        }
        "Grok" => home.join(".grok").exists() || command_exists("grok"),
        // #1402: CodeWhale has no rules target (see `targets.rs`) — detection
        // is kept here so `doctor` and the setup summary can report it.
        "CodeWhale" => {
            crate::core::editor_registry::codewhale_dir(home).exists()
                || crate::core::editor_registry::codewhale_legacy_dir(home).exists()
                || command_exists("codewhale")
        }
        "Cursor" => home.join(".cursor").exists(),
        "Windsurf" => home.join(".codeium/windsurf").exists(),
        "Gemini CLI" => home.join(".gemini").exists(),
        "VS Code" => detect_vscode_installed(home),
        "Copilot CLI" => home.join(".copilot").exists() || command_exists("copilot"),
        "Zed" => crate::core::editor_registry::zed_config_dir(home).exists(),
        "Cline" => detect_extension_installed(home, "saoudrizwan.claude-dev"),
        "Roo Code" => detect_extension_installed(home, "rooveterinaryinc.roo-cline"),
        "OpenCode" => home.join(".config/opencode").exists(),
        "Continue" => detect_extension_installed(home, "continue.continue"),
        "Amp" => command_exists("amp") || home.join(".ampcoder").exists(),
        "Qwen Code" => home.join(".qwen").exists(),
        "Trae" => home.join(".trae").exists(),
        "Amazon Q Developer" => home.join(".aws/amazonq").exists(),
        "JetBrains IDEs" => detect_jetbrains_installed(home),
        "Antigravity" => home.join(".gemini/antigravity").exists(),
        "Pi Coding Agent" => {
            home.join(".pi").exists()
                || crate::core::editor_registry::pi_agent_dir(home).exists()
                || command_exists("pi")
        }
        "Oh My Pi" => {
            crate::core::editor_registry::omp_agent_dir(home).exists() || command_exists("omp")
        }
        "AWS Kiro" => home.join(".kiro").exists(),
        "Crush" => home.join(".config/crush").exists() || command_exists("crush"),
        "Verdent" => home.join(".verdent").exists(),
        // Augment ships as either the `auggie` CLI (writes to ~/.augment/) or
        // the VS Code extension (`augment.vscode-augment` globalStorage).
        "Augment" => {
            command_exists("auggie")
                || home.join(".augment").exists()
                || detect_extension_installed(home, "augment.vscode-augment")
        }
        "OpenClaw" => home.join(".openclaw").exists() || command_exists("openclaw"),
        "Hermes Agent" => home.join(".hermes").exists() || command_exists("hermes"),
        _ => false,
    }
}

pub(super) fn command_exists(name: &str) -> bool {
    crate::core::pathutil::find_on_path(name).is_some()
}

fn detect_vscode_installed(_home: &std::path::Path) -> bool {
    let check_dir = |dir: PathBuf| -> bool {
        dir.join("settings.json").exists() || dir.join("mcp.json").exists()
    };

    #[cfg(target_os = "macos")]
    if check_dir(_home.join("Library/Application Support/Code/User")) {
        return true;
    }
    #[cfg(target_os = "linux")]
    if check_dir(_home.join(".config/Code/User")) {
        return true;
    }
    if check_dir(_home.join(".config/Code - Insiders/User")) {
        return true;
    }
    if check_dir(_home.join(".vscode-server/data/User")) {
        return true;
    }
    #[cfg(target_os = "windows")]
    if let Ok(appdata) = std::env::var("APPDATA") {
        if check_dir(PathBuf::from(&appdata).join("Code/User")) {
            return true;
        }
    }
    false
}

fn detect_jetbrains_installed(home: &std::path::Path) -> bool {
    #[cfg(target_os = "macos")]
    if home.join("Library/Application Support/JetBrains").exists() {
        return true;
    }
    #[cfg(target_os = "linux")]
    if home.join(".config/JetBrains").exists() {
        return true;
    }
    home.join(".jb-mcp.json").exists()
}

fn detect_extension_installed(_home: &std::path::Path, extension_id: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        if _home
            .join(format!(
                "Library/Application Support/Code/User/globalStorage/{extension_id}"
            ))
            .exists()
        {
            return true;
        }
    }
    #[cfg(target_os = "linux")]
    {
        if _home
            .join(format!(".config/Code/User/globalStorage/{extension_id}"))
            .exists()
        {
            return true;
        }
        if _home
            .join(format!(
                ".config/Code - Insiders/User/globalStorage/{extension_id}"
            ))
            .exists()
        {
            return true;
        }
        if _home
            .join(format!(
                ".vscode-server/data/User/globalStorage/{extension_id}"
            ))
            .exists()
        {
            return true;
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            if std::path::PathBuf::from(&appdata)
                .join(format!("Code/User/globalStorage/{extension_id}"))
                .exists()
            {
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Target definitions
// ---------------------------------------------------------------------------

/// GH #1435: Check whether lean-ctx is actually connected to a given tool:
/// one of the tool's MCP config files references lean-ctx. A config file that
/// exists but cannot be read counts as connected (fail-open); a tool without
/// any config does not (GH #2362).
pub(super) fn is_mcp_configured(target: &RulesTarget, home: &std::path::Path) -> bool {
    use crate::core::editor_registry as registry;

    // Pi is no MCP editor target: it reaches lean-ctx through the pi-lean-ctx
    // package, which Pi lists in its settings and `init --agent pi` configures.
    if target.name == "Pi Coding Agent" {
        let agent_dir = registry::pi_agent_dir(home);
        return agent_dir.join("extensions/pi-lean-ctx").exists()
            || config_mentions_lean_ctx(&agent_dir.join("settings.json"));
    }

    let editors = registry::build_targets(home);
    // Some tools are registered under other names than their rules target
    // ("Augment CLI" and "Augment (VS Code)" share the "Augment" rules), so
    // fall back to the agent key. The name goes first: it is more specific.
    let by_name = editors.iter().any(|e| e.name == target.name);
    let key = super::rules_agent_key(target.name);
    editors
        .iter()
        .filter(|e| {
            if by_name {
                e.name == target.name
            } else {
                Some(e.agent_key.as_str()) == key
            }
        })
        .any(|e| config_mentions_lean_ctx(&e.config_path))
}

fn config_mentions_lean_ctx(path: &std::path::Path) -> bool {
    path.exists() && std::fs::read_to_string(path).map_or(true, |s| s.contains("lean-ctx"))
}

pub(super) fn is_named_agent_ready(name: &str, home: &std::path::Path) -> bool {
    let targets = crate::core::editor_registry::build_targets(home);
    let Some(target) = targets.iter().find(|target| target.name == name) else {
        return false;
    };
    if !target.detect_path.exists() || !target.config_path.exists() {
        return false;
    }
    match std::fs::read_to_string(&target.config_path) {
        Ok(content) => content.contains("lean-ctx"),
        Err(_) => true,
    }
}
