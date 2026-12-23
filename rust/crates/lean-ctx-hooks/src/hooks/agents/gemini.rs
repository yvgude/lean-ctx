// SPDX-License-Identifier: Apache-2.0
use super::super::{mcp_server_quiet_mode, resolve_hook_command_binary};
use super::governor_hosts::{GEMINI_WRITE_MATCHER, event_array, hooks_object, strip_group_hooks};
use super::shared::{
    install_standard_hook_scripts, is_own_hook_command, read_agent_json_config,
    read_agent_text_config, report_unreadable_agent_config, write_agent_json_config,
};
use lean_ctx::core::config::{Config, RulesInjection, RulesScope};

pub(crate) fn install_gemini_hook() {
    let Some(home) = lean_ctx::core::home::resolve_home_dir() else {
        tracing::error!("Cannot resolve home directory");
        return;
    };

    install_gemini_hook_scripts(&home);
    install_gemini_hook_config(&home);

    // Dedicated rules-injection mode (#343): register the lean-ctx-owned rules
    // file via .gemini/settings.json `context.fileName` (Gemini discovers context
    // files by name; the file itself is written by rules_inject) and strip any
    // block a prior shared install left in GEMINI.md. Shared mode reverses it.
    let cfg = Config::load();
    let dedicated_global = cfg.rules_injection_effective() == RulesInjection::Dedicated
        && cfg.rules_scope_effective() != RulesScope::Project;
    if dedicated_global {
        register_gemini_context_filename(&home);
        strip_gemini_md_block(&home);
    } else {
        unregister_gemini_context_filename(&home);
    }
}

fn gemini_settings_path(home: &std::path::Path) -> std::path::PathBuf {
    home.join(".gemini").join("settings.json")
}

fn read_gemini_settings(home: &std::path::Path) -> Option<serde_json::Value> {
    let content = std::fs::read_to_string(gemini_settings_path(home)).ok()?;
    lean_ctx::core::jsonc::parse_jsonc(&content).ok()
}

/// Normalize `context.fileName` to a string array and return a mutable handle.
/// Seeds the default `["GEMINI.md"]` when absent so the user's GEMINI.md keeps
/// being discovered after we add our entry.
fn context_filename_array(root: &mut serde_json::Value) -> Option<&mut Vec<serde_json::Value>> {
    let obj = root.as_object_mut()?;
    let context = obj
        .entry("context".to_string())
        .or_insert_with(|| serde_json::json!({}));
    if !context.is_object() {
        *context = serde_json::json!({});
    }
    let ctx_obj = context.as_object_mut()?;
    let entry = ctx_obj
        .entry("fileName".to_string())
        .or_insert_with(|| serde_json::json!(["GEMINI.md"]));
    match entry {
        serde_json::Value::String(s) => {
            *entry = serde_json::json!([s.clone()]);
        }
        serde_json::Value::Array(_) => {}
        _ => *entry = serde_json::json!(["GEMINI.md"]),
    }
    entry.as_array_mut()
}

/// Add `LEANCTX.md` to `context.fileName` (idempotent), preserving GEMINI.md.
fn register_gemini_context_filename(home: &std::path::Path) {
    let name = lean_ctx::rules_inject::GEMINI_DEDICATED_CONTEXT_FILENAME;
    let path = gemini_settings_path(home);
    let result = read_agent_json_config(&path, "gemini").and_then(|before| {
        let mut json = before.clone();
        if let Some(arr) = context_filename_array(&mut json) {
            if arr.iter().any(|v| v.as_str() == Some(name)) {
                return Ok(false);
            }
            arr.push(serde_json::Value::String(name.to_string()));
        }
        write_agent_json_config(&path, "gemini", &before, &json)
    });
    match result {
        Ok(true) if !mcp_server_quiet_mode() => eprintln!(
            "  \x1b[32m✓\x1b[0m Gemini rules registered in settings.json context.fileName"
        ),
        Ok(_) => {}
        Err(error) => report_unreadable_agent_config("Gemini", &error),
    }
}

/// Remove `LEANCTX.md` from `context.fileName` (shared-mode cleanup / toggle-back
/// and uninstall). Collapses back to the implicit default when only
/// `["GEMINI.md"]` remains.
pub fn unregister_gemini_context_filename(home: &std::path::Path) {
    let name = lean_ctx::rules_inject::GEMINI_DEDICATED_CONTEXT_FILENAME;
    let Some(original) = read_gemini_settings(home) else {
        return;
    };
    let mut json = original.clone();
    let Some(context) = json.get_mut("context").and_then(|c| c.as_object_mut()) else {
        return;
    };
    let Some(arr) = context.get_mut("fileName").and_then(|v| v.as_array_mut()) else {
        return;
    };
    let before = arr.len();
    arr.retain(|v| v.as_str() != Some(name));
    if arr.len() == before {
        return;
    }
    if arr.len() == 1 && arr[0].as_str() == Some("GEMINI.md") {
        context.remove("fileName");
        if context.is_empty()
            && let Some(obj) = json.as_object_mut()
        {
            obj.remove("context");
        }
    }
    if let Err(error) =
        write_agent_json_config(&gemini_settings_path(home), "gemini", &original, &json)
    {
        report_unreadable_agent_config("Gemini", &error);
    }
}

/// Strip the lean-ctx block from the global GEMINI.md (dedicated mode).
fn strip_gemini_md_block(home: &std::path::Path) {
    let gemini_md = home.join(".gemini").join("GEMINI.md");
    if gemini_md
        .metadata()
        .is_ok_and(|m| m.is_file())
        .then(|| std::fs::read_to_string(&gemini_md).ok())
        .flatten()
        .is_some_and(|c| c.contains(lean_ctx::core::rules_canonical::START_MARK))
    {
        lean_ctx::marked_block::remove_from_file(
            &gemini_md,
            lean_ctx::core::rules_canonical::START_MARK,
            lean_ctx::core::rules_canonical::END_MARK,
            true,
            "Gemini GEMINI.md lean-ctx block",
        );
    }
}

pub(crate) fn install_gemini_hook_scripts(home: &std::path::Path) {
    let hooks_dir = home.join(".gemini").join("hooks");
    install_standard_hook_scripts(
        &hooks_dir,
        home,
        "lean-ctx-rewrite-gemini.sh",
        "lean-ctx-redirect-gemini.sh",
    );
}

const GEMINI_SHELL_MATCHER: &str = "shell|execute_command|run_shell_command";
const GEMINI_READ_MATCHER: &str = "read_file|read_many_files|grep|search|list_dir|glob|list_files";

pub(crate) fn install_gemini_hook_config(home: &std::path::Path) {
    let settings_path = gemini_settings_path(home);
    let settings_content = match read_agent_text_config(&settings_path) {
        Ok(content) => content,
        Err(error) => {
            report_unreadable_agent_config("Gemini", &error);
            return;
        }
    };

    let has_new_format = settings_content.contains("hook rewrite")
        && settings_content.contains("hook redirect")
        && settings_content.contains("\"type\"")
        && settings_content.contains("\"matcher\"");
    let has_old_hooks = settings_content.contains("lean-ctx-rewrite")
        || settings_content.contains("lean-ctx-redirect")
        || (settings_content.contains("hook rewrite") && !settings_content.contains("\"matcher\""));
    let missing_observe = !settings_content.contains("hook observe")
        || crate::hooks::content_has_split_hook_command(&settings_content);
    let missing_write_guard = !settings_content.contains("hook write-guard");

    if has_new_format && !has_old_hooks && !missing_observe && !missing_write_guard {
        return;
    }

    match install_gemini_hooks(&settings_path, "redirect") {
        Ok(()) if !mcp_server_quiet_mode() => eprintln!(
            "Installed Gemini CLI hooks at {}",
            settings_path.parent().unwrap_or(&settings_path).display()
        ),
        Ok(()) => {}
        Err(error) => report_unreadable_agent_config("Gemini", &error),
    }
}

/// Install deny-variant hooks for Gemini in Replace mode.
/// Replaces the redirect BeforeTool hook with a deny hook.
pub(crate) fn install_gemini_deny_hook(home: &std::path::Path) {
    match install_gemini_hooks(&gemini_settings_path(home), "deny") {
        Ok(()) if !mcp_server_quiet_mode() => {
            eprintln!("  \x1b[32m✓\x1b[0m Gemini deny hook installed (Replace mode)");
        }
        Ok(()) => {}
        Err(error) => report_unreadable_agent_config("Gemini", &error),
    }
}

/// The Gemini CLI hook set with `read_action` (`redirect` or `deny`) on the
/// native read tools.
fn install_gemini_hooks(settings_path: &std::path::Path, read_action: &str) -> Result<(), String> {
    merge_gemini_settings_hooks(
        settings_path,
        "gemini",
        &[
            ("BeforeTool", GEMINI_SHELL_MATCHER, "rewrite"),
            ("BeforeTool", GEMINI_READ_MATCHER, read_action),
            ("BeforeTool", GEMINI_WRITE_MATCHER, "write-guard"),
            ("AfterTool", ".*", "observe"),
        ],
    )
}

/// Puts lean-ctx's `(event, matcher, action)` hooks into the settings file that
/// Gemini CLI and Antigravity share. Earlier lean-ctx entries for these actions
/// are replaced; every other hook, event and key stays.
pub(super) fn merge_gemini_settings_hooks(
    settings_path: &std::path::Path,
    agent_id: &str,
    entries: &[(&str, &str, &str)],
) -> Result<(), String> {
    let binary = resolve_hook_command_binary();
    let before = read_agent_json_config(settings_path, agent_id)?;
    let mut root = before.clone();
    let Some(hooks) = hooks_object(&mut root) else {
        return Ok(());
    };

    let mut stale: Vec<String> = entries.iter().map(|e| format!("hook {}", e.2)).collect();
    // The read tools are either redirected or denied, never both.
    if entries.iter().any(|e| matches!(e.2, "redirect" | "deny")) {
        stale.extend(["hook redirect".to_string(), "hook deny".to_string()]);
    }
    let stale: Vec<&str> = stale.iter().map(String::as_str).collect();
    strip_group_hooks(hooks, &stale);
    // Old installs wrote the command without a `hooks` group.
    for list in hooks.values_mut().filter_map(|v| v.as_array_mut()) {
        list.retain(|entry| {
            !entry["command"]
                .as_str()
                .is_some_and(|command| is_own_hook_command(command, &stale))
        });
    }

    for (event, matcher, action) in entries {
        let command = crate::hooks::hook_shell_command(&binary, action);
        super::claude::ensure_command_hook(event_array(hooks, event), matcher, &command);
    }
    write_agent_json_config(settings_path, agent_id, &before, &root).map(|_| ())
}

#[cfg(test)]
mod dedicated_tests {
    use super::*;

    fn temp_home(tag: &str) -> std::path::PathBuf {
        let home =
            std::env::temp_dir().join(format!("leanctx_gemini_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".gemini")).unwrap();
        home
    }

    fn read_filenames(home: &std::path::Path) -> Vec<String> {
        let content = std::fs::read_to_string(gemini_settings_path(home)).unwrap();
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();
        json["context"]["fileName"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn register_seeds_default_and_adds_leanctx() {
        let home = temp_home("seed");
        register_gemini_context_filename(&home);
        assert_eq!(read_filenames(&home), vec!["GEMINI.md", "LEANCTX.md"]);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn register_is_idempotent() {
        let home = temp_home("idem");
        register_gemini_context_filename(&home);
        register_gemini_context_filename(&home);
        assert_eq!(read_filenames(&home), vec!["GEMINI.md", "LEANCTX.md"]);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn register_preserves_existing_user_entries() {
        let home = temp_home("preserve");
        std::fs::write(
            gemini_settings_path(&home),
            r#"{"context":{"fileName":["AGENTS.md","GEMINI.md"]}}"#,
        )
        .unwrap();
        register_gemini_context_filename(&home);
        assert_eq!(
            read_filenames(&home),
            vec!["AGENTS.md", "GEMINI.md", "LEANCTX.md"]
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn register_normalizes_string_form() {
        let home = temp_home("string");
        std::fs::write(
            gemini_settings_path(&home),
            r#"{"context":{"fileName":"GEMINI.md"}}"#,
        )
        .unwrap();
        register_gemini_context_filename(&home);
        assert_eq!(read_filenames(&home), vec!["GEMINI.md", "LEANCTX.md"]);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn unregister_collapses_to_default() {
        let home = temp_home("collapse");
        register_gemini_context_filename(&home);
        unregister_gemini_context_filename(&home);
        let content = std::fs::read_to_string(gemini_settings_path(&home)).unwrap();
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert!(
            json.get("context").is_none(),
            "context should be removed when only default remained: {content}"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn unregister_preserves_other_entries() {
        let home = temp_home("unreg_preserve");
        std::fs::write(
            gemini_settings_path(&home),
            r#"{"context":{"fileName":["AGENTS.md","LEANCTX.md"]}}"#,
        )
        .unwrap();
        unregister_gemini_context_filename(&home);
        assert_eq!(read_filenames(&home), vec!["AGENTS.md"]);
        let _ = std::fs::remove_dir_all(&home);
    }
}
