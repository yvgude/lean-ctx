// SPDX-License-Identifier: Apache-2.0
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::super::{
    REDIRECT_SCRIPT_GENERIC, generate_compact_rewrite_script, is_inside_git_repo, make_executable,
    resolve_binary_path_for_bash, write_file, write_wrapper_file,
};

pub(super) fn install_standard_hook_scripts(
    hooks_dir: &std::path::Path,
    home: &std::path::Path,
    rewrite_name: &str,
    redirect_name: &str,
) {
    let _ = std::fs::create_dir_all(hooks_dir);

    // #719: never re-stamp a working portable wrapper with an absolute path.
    let binary = resolve_binary_path_for_bash();
    let rewrite_path = hooks_dir.join(rewrite_name);
    let rewrite_script = generate_compact_rewrite_script(&binary);
    write_wrapper_file(&rewrite_path, &rewrite_script, home);
    make_executable(&rewrite_path);

    let redirect_path = hooks_dir.join(redirect_name);
    write_file(&redirect_path, REDIRECT_SCRIPT_GENERIC);
    make_executable(&redirect_path);
}

/// The command that repeats a refused update; `agent_id` is empty for the
/// shared writers, which only know the display name.
fn rerun_command(agent_id: &str) -> String {
    if agent_id.is_empty() {
        "`lean-ctx setup`".to_string()
    } else {
        format!("`lean-ctx init --agent {agent_id}`")
    }
}

/// A user file as text for a merge, or `""` when it is missing. A file that
/// exists but cannot be read (permissions, not UTF-8) is an error: treating it
/// as empty replaced the user's content with only the lean-ctx part.
pub(in crate::hooks) fn read_agent_text_config(path: &Path) -> Result<String, String> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(content),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(format!(
            "cannot read {}: {error}; it was left unchanged. Make it readable UTF-8 text \
             (or move it aside) and run lean-ctx again.",
            path.display()
        )),
    }
}

/// An agent's JSON settings file as a JSON object for a merge, or `{}` when it
/// is missing or blank. A file that cannot be read or parsed, or whose root is
/// not an object, is an error and is left byte-identical: replacing it with
/// `{}` dropped every other setting of the user. `agent_id` names the
/// `lean-ctx init --agent` to rerun.
pub(in crate::hooks) fn read_agent_json_config(
    path: &Path,
    agent_id: &str,
) -> Result<Value, String> {
    let content = read_agent_text_config(path)?;
    if content.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    let refused = |why: String| {
        format!(
            "{} is not valid JSON ({why}); it was left unchanged. Fix it (or move it aside) \
             and run {} again.",
            path.display(),
            rerun_command(agent_id)
        )
    };
    let root = lean_ctx::core::jsonc::parse_jsonc(&content).map_err(|e| refused(e.to_string()))?;
    if root.is_object() {
        Ok(root)
    } else {
        Err(refused("the top level is not an object".to_string()))
    }
}

/// An agent's TOML config as text for a merge, or `""` when it is missing. A file
/// that cannot be read or parsed is an error and stays byte-identical.
pub(in crate::hooks) fn read_agent_toml_config(
    path: &Path,
    agent_id: &str,
) -> Result<String, String> {
    let content = read_agent_text_config(path)?;
    if let Err(error) = content.parse::<toml_edit::DocumentMut>() {
        return Err(format!(
            "{} is not valid TOML ({}); it was left unchanged. Fix it (or move it aside) and run \
             {} again.",
            path.display(),
            error.message(),
            rerun_command(agent_id)
        ));
    }
    Ok(content)
}

/// Writes `content`, made from the text `base` that the caller read (`""` for a
/// missing or empty file), through the atomic writer with backup; `Ok(false)`
/// when the file already holds it. A file that no longer holds `base` is an
/// error and stays as it is. Report success to the user only on `Ok`.
pub(in crate::hooks) fn write_agent_config(
    path: &Path,
    base: &str,
    content: &str,
) -> Result<bool, String> {
    if std::fs::read_to_string(path).is_ok_and(|current| current == content) {
        return Ok(false);
    }
    let base = (!base.is_empty() || path.exists()).then_some(base);
    lean_ctx::config_io::write_edited(path, base, content)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    Ok(true)
}

/// Writes a merged JSON config. `before` is the value the merge started from;
/// a file that now holds another value was changed by another program and stays
/// as it is.
/// Refuses when the merge replaced a user value of another type with its own
/// object or list (`"hooks": "…"`, `"mcpServers": []`): lean-ctx cannot merge
/// into such a file, so it stays as it is.
pub(in crate::hooks) fn write_agent_json_config(
    path: &Path,
    agent_id: &str,
    before: &Value,
    after: &Value,
) -> Result<bool, String> {
    if before == after {
        return Ok(false);
    }
    if let Some(key) = replaced_user_value(before, after) {
        return Err(format!(
            "`{key}` in {} has an unexpected type; the file was left unchanged. Fix it (or move \
             it aside) and run {} again.",
            path.display(),
            rerun_command(agent_id)
        ));
    }
    let content = serde_json::to_string_pretty(after)
        .map_err(|error| format!("cannot serialize {}: {error}", path.display()))?;
    let current = read_agent_text_config(path)?;
    // A missing or blank file has nothing to lose, and some callers start it
    // from a template instead of `{}`.
    if !current.trim().is_empty()
        && lean_ctx::core::jsonc::parse_jsonc(&current).ok().as_ref() != Some(before)
    {
        return Err(format!(
            "{} was changed by another program meanwhile; it was left unchanged. Run {} again.",
            path.display(),
            rerun_command(agent_id)
        ));
    }
    write_agent_config(path, &current, &content)
}

/// [`write_agent_json_config`] that reports a refusal or failed write to the
/// user. `None` when the file was not updated, else whether it changed.
pub(super) fn save_agent_json_config(
    agent: &str,
    agent_id: &str,
    path: &Path,
    before: &Value,
    after: &Value,
) -> Option<bool> {
    match write_agent_json_config(path, agent_id, before, after) {
        Ok(changed) => Some(changed),
        Err(error) => {
            report_unreadable_agent_config(agent, &error);
            None
        }
    }
}

/// Adds or refreshes the lean-ctx block between `start` and `end` in a user's
/// rules file, below the user's own text. `Ok(false)` when it is current; an
/// unreadable file is an error and stays as it is.
pub(super) fn upsert_marked_block(
    path: &Path,
    start: &str,
    end: &str,
    block: &str,
) -> Result<bool, String> {
    let existing = read_agent_text_config(path)?;
    let user = if lean_ctx::marked_block::contains_marker_line(&existing, start) {
        lean_ctx::marked_block::remove_content(&existing, start, end)
    } else {
        existing.clone()
    };
    let user = user.trim_end();
    let separator = if user.is_empty() { "" } else { "\n\n" };
    write_agent_config(path, &existing, &format!("{user}{separator}{block}\n"))
}

/// The dotted key of a non-null value that became an object or list without
/// being kept in it (a string wrapped into a list survives).
fn replaced_user_value(before: &Value, after: &Value) -> Option<String> {
    let (Value::Object(before), Value::Object(after)) = (before, after) else {
        return None;
    };
    before.iter().find_map(|(key, old)| {
        let new = after.get(key)?;
        match (old, new) {
            (Value::Object(_), Value::Object(_)) => {
                replaced_user_value(old, new).map(|inner| format!("{key}.{inner}"))
            }
            (Value::Null, _) | (Value::Array(_), Value::Array(_)) => None,
            (_, Value::Array(list)) if list.contains(old) => None,
            (_, Value::Object(_) | Value::Array(_)) => Some(key.clone()),
            _ => None,
        }
    })
}

/// True when `command` runs lean-ctx for one of `actions` (`"hook rewrite"`, …),
/// under any binary path, or is one of its legacy scripts. For hosts whose hook
/// entries are flat; a user wrapper around lean-ctx is not ours (#1879).
pub(super) fn is_own_hook_command(command: &str, actions: &[&str]) -> bool {
    let hook = serde_json::json!({ "type": "command", "command": command });
    actions
        .iter()
        .any(|action| super::claude::is_lean_ctx_command_for(&hook, action))
}

/// A refused settings file is reported even in quiet mode: the hooks or
/// permissions it should carry are missing until the file is fixed.
pub(in crate::hooks) fn report_unreadable_agent_config(agent: &str, error: &str) {
    tracing::error!("{agent} settings not updated: {error}");
    eprintln!("  \x1b[31m✗\x1b[0m {agent} settings not updated: {error}");
}

pub(super) fn prepare_project_rules_path(global: bool, file_name: &str) -> Option<PathBuf> {
    let scope = lean_ctx::core::config::Config::load().rules_scope_effective();
    if global || scope == lean_ctx::core::config::RulesScope::Global {
        eprintln!(
            "Global mode: skipping project-local {file_name} (use without --global in a project)."
        );
        return None;
    }

    let cwd = std::env::current_dir().unwrap_or_default();
    if !is_inside_git_repo(&cwd)
        || cwd == lean_ctx::core::home::resolve_home_dir().unwrap_or_default()
    {
        eprintln!("  Skipping {file_name}: not inside a git repository or in home directory.");
        return None;
    }

    let rules_path = PathBuf::from(file_name);
    if rules_path.exists() {
        let content = std::fs::read_to_string(&rules_path).unwrap_or_default();
        if content.contains("lean-ctx") {
            eprintln!("{file_name} already configured.");
            return None;
        }
    }

    Some(rules_path)
}

/// Writes lean-ctx's rules into the project file from
/// [`prepare_project_rules_path`], below any text the user already has there.
/// False when the file could not be read or written; the reason is printed.
pub(super) fn write_project_rules(agent: &str, path: &Path, rules: &str) -> bool {
    let result = read_agent_text_config(path).and_then(|existing| {
        let user = existing.trim_end();
        if user.is_empty() {
            write_agent_config(path, &existing, rules)
        } else {
            write_agent_config(path, &existing, &format!("{user}\n\n{rules}"))
        }
    });
    match result {
        Ok(_) => true,
        Err(error) => {
            report_unreadable_agent_config(agent, &error);
            false
        }
    }
}

#[cfg(test)]
pub(super) use lean_ctx::core::claude_md::count_marker_lines;
pub(super) use lean_ctx::core::claude_md::{
    contains_managed_md_block, managed_md_is_current, remove_managed_md_blocks,
};
