#[allow(clippy::wildcard_imports)]
use super::super::shared::*;
use super::super::{WriteAction, WriteOptions, WriteResult};
use crate::core::editor_registry::types::EditorTarget;

pub(crate) fn write_opencode_config(
    target: &EditorTarget,
    binary: &str,
    opts: WriteOptions,
) -> Result<WriteResult, String> {
    // #2295: only an OpenCode known to be 2.x gets `codemode: false`; 1.x
    // rejects the whole config on the key.
    let code_mode_key = crate::core::home::resolve_home_dir()
        .is_some_and(|home| crate::core::opencode_config::code_mode_key_supported(&home));
    write_opencode_config_with(target, binary, opts, code_mode_key)
}

/// The lean-ctx server entry for `opencode.json`. `codemode` is taken from the
/// existing entry when it has one (the user's choice, or what lean-ctx wrote
/// before); otherwise it is set to `false` when `code_mode_key` says the
/// installed OpenCode accepts it (#2295).
pub(crate) fn opencode_server_entry(
    binary: &str,
    existing: Option<&serde_json::Value>,
    code_mode_key: bool,
) -> serde_json::Value {
    use crate::core::opencode_config::{CODE_MODE_KEY, disable_code_mode};
    let mut entry = serde_json::json!({
        "type": "local",
        "command": [binary],
        "enabled": true
    });
    if let Some(value) = existing.and_then(|e| e.get(CODE_MODE_KEY)) {
        entry[CODE_MODE_KEY] = value.clone();
    } else if code_mode_key {
        disable_code_mode(&mut entry);
    }
    entry
}

pub(crate) fn write_opencode_config_with(
    target: &EditorTarget,
    binary: &str,
    opts: WriteOptions,
    code_mode_key: bool,
) -> Result<WriteResult, String> {
    if target.config_path.exists() {
        let content = std::fs::read_to_string(&target.config_path).map_err(|e| e.to_string())?;
        let mut json = match crate::core::jsonc::parse_jsonc(&content) {
            Ok(v) => v,
            Err(_e) => {
                return handle_invalid_json_write(
                    &target.config_path,
                    &content,
                    "mcp",
                    "lean-ctx",
                    &opencode_server_entry(binary, None, code_mode_key),
                    opts.overwrite_invalid,
                );
            }
        };
        let obj = json
            .as_object_mut()
            .ok_or_else(|| "root JSON must be an object".to_string())?;
        let mcp = obj.entry("mcp").or_insert_with(|| serde_json::json!({}));
        let mcp_obj = mcp
            .as_object_mut()
            .ok_or_else(|| "\"mcp\" must be an object".to_string())?;

        let existing = mcp_obj.get("lean-ctx").cloned();
        let desired = opencode_server_entry(binary, existing.as_ref(), code_mode_key);
        if existing.as_ref() == Some(&desired) {
            // MCP entry unchanged — but stale deny permissions may linger (#1451).
            if strip_shadow_denies_if_disabled(obj) {
                let formatted = serde_json::to_string_pretty(&json).map_err(|e| e.to_string())?;
                crate::config_io::write_edited(&target.config_path, Some(&content), &formatted)?;
                return Ok(WriteResult {
                    action: WriteAction::Updated,
                    note: Some("removed stale shadow-mode deny permissions".into()),
                });
            }
            return Ok(WriteResult {
                action: WriteAction::Already,
                note: None,
            });
        }
        mcp_obj.insert("lean-ctx".to_string(), desired);

        // #1451: strip shadow-mode deny entries when shadow_mode is off.
        // Without this, an MCP update preserves stale deny entries that
        // the hook installer would have removed — but only if it ran after.
        let _ = strip_shadow_denies_if_disabled(obj);

        let formatted = serde_json::to_string_pretty(&json).map_err(|e| e.to_string())?;
        crate::config_io::write_edited(&target.config_path, Some(&content), &formatted)?;
        return Ok(WriteResult {
            action: WriteAction::Updated,
            note: None,
        });
    }

    write_opencode_fresh(&target.config_path, binary, None, code_mode_key)
}

pub(crate) fn write_opencode_fresh(
    path: &std::path::Path,
    binary: &str,
    note: Option<String>,
    code_mode_key: bool,
) -> Result<WriteResult, String> {
    let content = serde_json::to_string_pretty(&serde_json::json!({
        "$schema": "https://opencode.ai/config.json",
        "mcp": { "lean-ctx": opencode_server_entry(binary, None, code_mode_key) }
    }))
    .map_err(|e| e.to_string())?;
    crate::config_io::write_edited(path, None, &content)?;
    Ok(WriteResult {
        action: if note.is_some() {
            WriteAction::Updated
        } else {
            WriteAction::Created
        },
        note,
    })
}

/// Strip the `ask`/`deny` permissions lean-ctx set on native read/grep/glob/bash
/// unless the user chose Replace mode. In OpenCode `ask` prompts on every native
/// call and refuses it headless, so it is a refusal by another name — the
/// default mode keeps native tools usable. Keeps permission entries the user
/// set themselves (external_directory, rm *, allow, etc.).
fn strip_shadow_denies_if_disabled(obj: &mut serde_json::Map<String, serde_json::Value>) -> bool {
    if crate::core::hook_mode::replace_mode_chosen() {
        return false;
    }
    let Some(perms) = obj.get_mut("permission").and_then(|p| p.as_object_mut()) else {
        return false;
    };
    const SHADOW_TOOLS: &[&str] = &["read", "grep", "glob", "bash"];
    let mut changed = false;
    for &tool in SHADOW_TOOLS {
        if matches!(
            perms.get(tool).and_then(|v| v.as_str()),
            Some("ask" | "deny")
        ) {
            perms.remove(tool);
            changed = true;
        }
    }
    if changed && perms.is_empty() {
        obj.remove("permission");
    }
    changed
}
