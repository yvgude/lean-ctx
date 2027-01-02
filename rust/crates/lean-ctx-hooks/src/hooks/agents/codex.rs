// SPDX-License-Identifier: Apache-2.0
use super::super::{
    ensure_codex_hooks_enabled as shared_ensure_codex_hooks_enabled, ensure_state_dir,
    install_codex_instruction_docs, mcp_server_quiet_mode, resolve_hook_command_binary,
    upsert_lean_ctx_codex_hook_entries,
};
use super::shared::{
    read_agent_json_config, read_agent_toml_config, report_unreadable_agent_config,
    save_agent_json_config, write_agent_config,
};

pub(crate) fn install_codex_runtime_hook() {
    let Some(codex_dir) = lean_ctx::core::home::resolve_codex_dir() else {
        tracing::error!("Cannot resolve codex directory");
        return;
    };
    if !ensure_state_dir(&codex_dir) {
        return;
    }

    let _ = install_codex_hook_config(&codex_dir);
}

pub fn install_codex_hook() {
    let Some(codex_dir) = lean_ctx::core::home::resolve_codex_dir() else {
        tracing::error!("Cannot resolve codex directory");
        return;
    };
    if !ensure_state_dir(&codex_dir) {
        return;
    }

    let hook_config_changed = install_codex_hook_config(&codex_dir);
    let legacy_rules_removed = remove_legacy_codex_instructions(&codex_dir);
    let installed_docs = install_codex_instruction_docs(&codex_dir);

    if !mcp_server_quiet_mode() {
        if hook_config_changed {
            eprintln!(
                "Installed Codex SessionStart/PreToolUse hooks (Bash/Read/Grep/Glob) at {}",
                codex_dir.display()
            );
        }
        if legacy_rules_removed {
            eprintln!("Removed the old Codex instructions.md block");
        }
        if installed_docs {
            eprintln!("Installed Codex instructions at {}", codex_dir.display());
        } else if !legacy_rules_removed {
            eprintln!("Codex AGENTS.md already configured.");
        }
    }
}

/// Codex never reads `$CODEX_HOME/instructions.md`; it loads `AGENTS.md`,
/// which carries the lean-ctx pointer block. Older installs wrote the
/// canonical rules block into `instructions.md`, so every mode strips that
/// stale block (deleting the file when nothing else is left) and never
/// writes it again. Returns whether a block was removed.
fn remove_legacy_codex_instructions(codex_dir: &std::path::Path) -> bool {
    let rules_path = codex_dir.join("instructions.md");
    let has_block = std::fs::read_to_string(&rules_path).is_ok_and(|c| {
        lean_ctx::marked_block::contains_marker_line(
            &c,
            lean_ctx::core::rules_canonical::START_MARK,
        )
    });
    if has_block {
        lean_ctx::marked_block::remove_from_file(
            &rules_path,
            lean_ctx::core::rules_canonical::START_MARK,
            lean_ctx::core::rules_canonical::END_MARK,
            true,
            "Codex legacy instructions.md rules",
        );
        if std::fs::read_to_string(&rules_path).is_ok_and(|c| c.trim().is_empty()) {
            let _ = std::fs::remove_file(&rules_path);
        }
    }
    has_block
}

fn install_codex_hook_config(codex_dir: &std::path::Path) -> bool {
    install_codex_hook_config_with(codex_dir, super::super::should_register_mcp())
}

/// The Codex hook install with the `[setup] auto_update_mcp` decision passed
/// in (#2335), so tests pin it without touching the global config. With
/// `register_mcp == false` hooks.json and `[features] codex_hooks` still
/// install; only the `[mcp_servers.lean-ctx]` entry is neither added nor
/// rewritten — a hand-managed entry stays byte-for-byte as the user left it.
fn install_codex_hook_config_with(codex_dir: &std::path::Path, register_mcp: bool) -> bool {
    let binary = resolve_hook_command_binary();
    let session_start_cmd = crate::hooks::hook_shell_command(&binary, "codex-session-start");
    let pre_tool_use_cmd = crate::hooks::hook_shell_command(&binary, "codex-pretooluse");
    let hooks_json_path = codex_dir.join("hooks.json");

    let mut changed = false;
    match read_agent_json_config(&hooks_json_path, "codex") {
        Ok(before) => {
            let mut root = before.clone();
            upsert_lean_ctx_codex_hook_entries(&mut root, &session_start_cmd, &pre_tool_use_cmd);
            // Observe hooks for context awareness
            let observe_cmd = crate::hooks::hook_shell_command(&binary, "observe");
            ensure_codex_observe_hooks(&mut root, &observe_cmd);
            changed = save_agent_json_config("Codex", "codex", &hooks_json_path, &before, &root)
                .unwrap_or(false);
        }
        Err(error) => report_unreadable_agent_config("Codex", &error),
    }

    let rewrite_path = codex_dir.join("hooks").join("lean-ctx-rewrite-codex.sh");
    if rewrite_path.exists() && std::fs::remove_file(&rewrite_path).is_ok() {
        changed = true;
    }

    let config_toml_path = lean_ctx::core::home::resolve_codex_config_path()
        .unwrap_or_else(|| codex_dir.join("config.toml"));
    let config_content = match read_agent_toml_config(&config_toml_path, "codex") {
        Ok(content) => content,
        Err(error) => {
            report_unreadable_agent_config("Codex", &error);
            return changed;
        }
    };
    // The refresh below strips a global project pin; keep the extra roots.
    if register_mcp {
        crate::hooks::project_pins::migrate_extra_roots(&config_content);
    }

    // Hybrid mode: ensure MCP server entry exists in config.toml so Codex
    // Desktop/Cloud can reach lean-ctx even without CLI hooks. #2335: honour
    // `[setup] auto_update_mcp = false` — the hooks still install below.
    let mcp_updated = if register_mcp {
        ensure_codex_mcp_server(
            &config_content,
            &binary,
            &super::super::mcp_server_env_pairs(),
        )
    } else {
        None
    };
    let mcp_changed = mcp_updated.is_some();
    let hooks_updated =
        ensure_codex_hooks_enabled(mcp_updated.as_deref().unwrap_or(&config_content));

    let final_content = hooks_updated
        .or(mcp_updated)
        .unwrap_or_else(|| config_content.clone());
    if final_content != config_content {
        if let Err(error) = write_agent_config(&config_toml_path, &config_content, &final_content) {
            report_unreadable_agent_config("Codex", &error);
            return changed;
        }
        changed = true;
        if !mcp_server_quiet_mode() {
            let what = if mcp_changed {
                "MCP server + hooks"
            } else {
                "hooks"
            };
            eprintln!(
                "Updated Codex config ({what}) in {}",
                config_toml_path.display()
            );
        }
    }

    changed
}

fn ensure_codex_observe_hooks(root: &mut serde_json::Value, observe_cmd: &str) -> bool {
    let original = root.clone();
    let is_observe = |command: &str| {
        command == observe_cmd
            || crate::hooks::support::is_lean_ctx_hook_command(command, "observe")
    };
    let Some(hooks_obj) = root
        .as_object_mut()
        .and_then(|r| r.get_mut("hooks"))
        .and_then(|h| h.as_object_mut())
    else {
        return false;
    };

    // The observer is best-effort telemetry. Its process has an internal
    // fail-open deadline; this host deadline leaves scheduling headroom while
    // ensuring telemetry can never stall a tool result.
    const OBSERVE_TIMEOUT_SECS: u64 = 4;
    const SESSION_END_OBSERVE_TIMEOUT_SECS: u64 = 3;
    // Shell output can be arbitrarily large and is already observed by
    // ctx_shell/the MCP pipeline. Restrict Codex's PostToolUse observer to
    // native edits, where code-health and provenance capture add unique value.
    const POST_TOOL_EDIT_MATCHER: &str = "Write|Edit|MultiEdit|StrReplace|str_replace_editor|edit_file|str_replace|replace_in_file|create_file|write_file|apply_patch";
    let observe_events = ["PostToolUse", "SessionStart", "SessionEnd"];
    for event in observe_events {
        let timeout_secs = if event == "SessionEnd" {
            SESSION_END_OBSERVE_TIMEOUT_SECS
        } else {
            OBSERVE_TIMEOUT_SECS
        };
        let observe_hook = serde_json::json!({
            "type": "command", "command": observe_cmd, "timeout": timeout_secs
        });
        let arr = hooks_obj
            .entry(event.to_string())
            .or_insert_with(|| serde_json::json!([]));
        let Some(entries) = arr.as_array_mut() else {
            continue;
        };

        normalize_codex_observe_hooks(
            entries,
            event,
            observe_cmd,
            timeout_secs,
            POST_TOOL_EDIT_MATCHER,
        );
        // Every observer now runs the same command; one per event is enough.
        let mut kept = false;
        super::claude::retain_group_hooks(entries, |hook| {
            let observe = hook
                .get("command")
                .and_then(|c| c.as_str())
                .is_some_and(is_observe);
            !observe || !std::mem::replace(&mut kept, true)
        });

        // Migration: if observe exists as a standalone entry (separate from the
        // lean-ctx session-start entry), merge it into the lean-ctx entry and
        // remove the standalone to prevent duplicate 'hook: <Event>' log lines.
        let observe_standalone_idx = entries.iter().position(|e| {
            let hooks = e.get("hooks").and_then(|h| h.as_array());
            let Some(hooks) = hooks else { return false };
            // Standalone = only has observe, no other lean-ctx commands
            hooks.len() == 1
                && hooks[0]
                    .get("command")
                    .and_then(|c| c.as_str())
                    .is_some_and(is_observe)
        });
        let leanctx_entry_idx = entries
            .iter()
            .position(|entry| crate::hooks::support::is_lean_ctx_codex_managed_entry(event, entry));
        if let (Some(standalone), Some(target)) = (observe_standalone_idx, leanctx_entry_idx) {
            // Remove standalone first (shifts indices if standalone < target)
            entries.remove(standalone);
            let target = if standalone < target {
                target - 1
            } else {
                target
            };
            // Merge observe into the lean-ctx entry
            if let Some(hooks_arr) = entries[target]
                .as_object_mut()
                .and_then(|e| e.get_mut("hooks"))
                .and_then(|h| h.as_array_mut())
            {
                let already = hooks_arr.iter().any(|h| {
                    h.get("command")
                        .and_then(|c| c.as_str())
                        .is_some_and(is_observe)
                });
                if !already {
                    hooks_arr.push(observe_hook.clone());
                }
            }
            continue;
        }

        // Already properly merged — nothing to do.
        let already_has_observe = entries.iter().any(|e| {
            e.get("hooks")
                .and_then(|h| h.as_array())
                .is_some_and(|hooks| {
                    hooks.iter().any(|hook| {
                        hook.get("command")
                            .and_then(|c| c.as_str())
                            .is_some_and(is_observe)
                    })
                })
        });
        if already_has_observe {
            continue;
        }

        // Merge into existing lean-ctx entry instead of creating a duplicate
        // that fires a separate `hook: <Event>` log line (GL #1398).
        let merged = entries.iter_mut().any(|entry| {
            let dominated = crate::hooks::support::is_lean_ctx_codex_managed_entry(event, entry);
            if !dominated {
                return false;
            }
            if let Some(hooks_arr) = entry
                .as_object_mut()
                .and_then(|e| e.get_mut("hooks"))
                .and_then(|h| h.as_array_mut())
            {
                hooks_arr.push(observe_hook.clone());
                return true;
            }
            false
        });

        if !merged {
            let matcher = if event == "PostToolUse" {
                POST_TOOL_EDIT_MATCHER
            } else {
                ".*"
            };
            entries.push(serde_json::json!({
                "matcher": matcher,
                "hooks": [observe_hook.clone()]
            }));
        }
    }

    *root != original
}

/// Normalize installed observer hooks without touching unrelated user hooks.
/// Existing installations used a universal PostToolUse matcher and a deadline
/// equal to Codex's own timeout, creating avoidable user-visible failures.
fn normalize_codex_observe_hooks(
    entries: &mut [serde_json::Value],
    event: &str,
    observe_cmd: &str,
    timeout_secs: u64,
    post_tool_edit_matcher: &str,
) {
    for entry in entries {
        let Some(hooks) = entry
            .get_mut("hooks")
            .and_then(|hooks| hooks.as_array_mut())
        else {
            continue;
        };
        let mut contains_observe = false;
        let mut only_observe = true;
        for hook in hooks {
            let is_observe = hook
                .get("command")
                .and_then(|command| command.as_str())
                .is_some_and(|command| {
                    command == observe_cmd
                        || crate::hooks::support::is_lean_ctx_hook_command(command, "observe")
                });
            if is_observe {
                contains_observe = true;
                if let Some(object) = hook.as_object_mut() {
                    object.insert("command".to_string(), serde_json::json!(observe_cmd));
                    object.insert("timeout".to_string(), serde_json::json!(timeout_secs));
                }
            } else {
                only_observe = false;
            }
        }
        if event == "PostToolUse" && contains_observe && only_observe {
            if let Some(object) = entry.as_object_mut() {
                object.insert(
                    "matcher".to_string(),
                    serde_json::json!(post_tool_edit_matcher),
                );
            }
        }
    }
}

/// Idempotent upsert of the `[mcp_servers.lean-ctx]` entry in Codex `config.toml`.
///
/// Uses a format-preserving TOML editor so existing user content/comments and an
/// orphaned `[mcp_servers.lean-ctx.env]` (issue #189) are normalized into a
/// single valid section instead of producing a duplicate table header.
///
/// `env_pairs` is injected (not read from global state) so the pure
/// config-rewriting logic is hermetically testable; the caller passes
/// [`crate::hooks::mcp_server_env_pairs`]. Existing `command`/`args` are left
/// untouched to respect user customization; env keys are upserted so a stale
/// install gains `LEAN_CTX_PROJECT_ROOT`/`LEAN_CTX_EXTRA_ROOTS` (#403). Returns
/// `None` when nothing changed, or when the file is not valid TOML (never
/// clobbers an unparseable user config).
fn ensure_codex_mcp_server(
    config_content: &str,
    binary: &str,
    env_pairs: &[(String, String)],
) -> Option<String> {
    let mut doc = config_content.parse::<toml_edit::DocumentMut>().ok()?;
    let original = doc.to_string();

    // `[mcp_servers]` stays implicit so we never emit a bare parent header.
    let servers = doc["mcp_servers"].or_insert(toml_edit::table());
    if let Some(t) = servers.as_table_mut() {
        t.set_implicit(true);
    }

    // `[mcp_servers.lean-ctx]` must be explicit so its header is rendered before
    // the `.env` child table (fixes the orphaned-env ordering from #189).
    let lean = servers["lean-ctx"].or_insert(toml_edit::table());
    let lean_tbl = lean.as_table_mut()?;
    lean_tbl.set_implicit(false);

    // Respect user customization: only fill `command`/`args` when absent.
    if !lean_tbl.contains_key("command") {
        lean_tbl["command"] = toml_edit::value(binary);
    }
    if !lean_tbl.contains_key("args") {
        let mut arr = toml_edit::Array::new();
        arr.push("mcp");
        lean_tbl["args"] = toml_edit::value(arr);
    } else if let Some(arr) = lean_tbl.get_mut("args").and_then(|a| a.as_array_mut()) {
        if arr.is_empty() {
            arr.push("mcp");
        }
    }

    // Ensure adequate timeouts: lean-ctx tools like ctx_compose can take
    // >60s on first invocation (tree-sitter parsing, index building).
    if !lean_tbl.contains_key("startup_timeout_sec") {
        lean_tbl["startup_timeout_sec"] = toml_edit::value(30);
    }
    if !lean_tbl.contains_key("tool_timeout_sec") {
        lean_tbl["tool_timeout_sec"] = toml_edit::value(120);
    }

    // A user-global entry must not pin one project for every session; heal the
    // pins earlier builds wrote (see `mcp_server_env_pairs`).
    crate::hooks::strip_project_scoped_env_toml(lean_tbl);
    if !env_pairs.is_empty() {
        let env = lean_tbl["env"].or_insert(toml_edit::table());
        if let Some(env_tbl) = env.as_table_mut() {
            for (key, val) in env_pairs {
                let key = key.as_str();
                if env_tbl.get(key).and_then(toml_edit::Item::as_str) != Some(val.as_str()) {
                    env_tbl[key] = toml_edit::value(val.as_str());
                }
            }
        }
    }

    let updated = doc.to_string();
    (updated != original).then_some(updated)
}

fn ensure_codex_hooks_enabled(config_content: &str) -> Option<String> {
    shared_ensure_codex_hooks_enabled(config_content)
}

// Codex deny is handled mode-aware by the codex-pretooluse handler at runtime:
// Bash is rewritten when possible, and registered Read/Grep/Glob calls use the
// safe redirect pipeline or an MCP suggestion in Replace mode. A separate deny
// hook is not needed because PreToolUse provides the decision point for all.

#[cfg(test)]
mod tests {
    use super::{
        ensure_codex_hooks_enabled, ensure_codex_mcp_server, ensure_codex_observe_hooks,
        upsert_lean_ctx_codex_hook_entries,
    };
    use serde_json::json;

    /// GH #1526: `rules_injection = off` must not write ANY Codex steering
    /// file (instructions.md rules block, AGENTS.md block, LEAN-CTX.md) — and
    /// it removes what a prior install left behind.
    #[test]
    fn rules_injection_off_writes_no_codex_steering_files() {
        let _lock = lean_ctx::core::data_dir::test_env_lock();
        let tmp = tempfile::tempdir().expect("temp codex dir");
        let codex_dir = tmp.path();

        // Simulate a prior shared install's artifacts.
        std::fs::write(
            codex_dir.join("LEAN-CTX.md"),
            "old lean-ctx steering content",
        )
        .expect("seed LEAN-CTX.md");
        std::fs::write(
            codex_dir.join("AGENTS.md"),
            format!(
                "# Global Agent Instructions\n\n{}\nlean-ctx block\n{}\n",
                lean_ctx::core::rules_canonical::AGENTS_BLOCK_START,
                lean_ctx::core::rules_canonical::AGENTS_BLOCK_END
            ),
        )
        .expect("seed AGENTS.md");
        std::fs::write(
            codex_dir.join("instructions.md"),
            format!(
                "{}\nold rules\n{}\n",
                lean_ctx::core::rules_canonical::START_MARK,
                lean_ctx::core::rules_canonical::END_MARK
            ),
        )
        .expect("seed instructions.md");

        lean_ctx::test_env::set_var("LEAN_CTX_RULES_INJECTION", "off");
        let docs_changed = crate::hooks::install_codex_instruction_docs(codex_dir);
        let rules_changed = super::remove_legacy_codex_instructions(codex_dir);
        lean_ctx::test_env::remove_var("LEAN_CTX_RULES_INJECTION");

        assert!(docs_changed, "stale steering artifacts must be removed");
        assert!(rules_changed, "stale instructions block must be removed");
        assert!(
            !codex_dir.join("LEAN-CTX.md").exists(),
            "off must remove the lean-ctx-owned LEAN-CTX.md"
        );
        let agents = std::fs::read_to_string(codex_dir.join("AGENTS.md")).unwrap_or_default();
        assert!(
            !agents.contains(lean_ctx::core::rules_canonical::AGENTS_BLOCK_START),
            "off must strip the AGENTS.md lean-ctx block: {agents}"
        );
        let instructions =
            std::fs::read_to_string(codex_dir.join("instructions.md")).unwrap_or_default();
        assert!(
            !instructions.contains(lean_ctx::core::rules_canonical::START_MARK),
            "off must strip the instructions.md rules block: {instructions}"
        );

        // Idempotent: a second run on the cleaned directory writes nothing.
        lean_ctx::test_env::set_var("LEAN_CTX_RULES_INJECTION", "off");
        let docs_again = crate::hooks::install_codex_instruction_docs(codex_dir);
        let rules_again = super::remove_legacy_codex_instructions(codex_dir);
        lean_ctx::test_env::remove_var("LEAN_CTX_RULES_INJECTION");
        assert!(!docs_again && !rules_again, "off must be idempotent");
    }

    /// Codex never reads `instructions.md`: a shared install keeps its guidance
    /// in AGENTS.md, strips the block older installs left in instructions.md
    /// (user text survives, a lean-ctx-only file goes) and is idempotent.
    #[test]
    fn shared_install_drops_legacy_instructions_and_keeps_agents_block() {
        let _lock = lean_ctx::core::data_dir::test_env_lock();
        let tmp = tempfile::tempdir().expect("temp codex dir");
        let codex_dir = tmp.path();
        let legacy = format!(
            "{}\nold rules\n{}\n",
            lean_ctx::core::rules_canonical::START_MARK,
            lean_ctx::core::rules_canonical::END_MARK
        );

        lean_ctx::test_env::set_var("LEAN_CTX_RULES_INJECTION", "shared");
        std::fs::write(
            codex_dir.join("instructions.md"),
            format!("my own notes\n\n{legacy}"),
        )
        .expect("seed instructions.md");
        crate::hooks::install_codex_instruction_docs(codex_dir);
        assert!(super::remove_legacy_codex_instructions(codex_dir));
        let kept = std::fs::read_to_string(codex_dir.join("instructions.md")).unwrap();
        assert_eq!(kept.trim(), "my own notes", "user text must survive");

        std::fs::write(codex_dir.join("instructions.md"), &legacy).expect("seed");
        assert!(super::remove_legacy_codex_instructions(codex_dir));
        assert!(
            !codex_dir.join("instructions.md").exists(),
            "a lean-ctx-only legacy file is removed"
        );
        assert!(!super::remove_legacy_codex_instructions(codex_dir));
        lean_ctx::test_env::remove_var("LEAN_CTX_RULES_INJECTION");

        let agents = std::fs::read_to_string(codex_dir.join("AGENTS.md")).unwrap();
        assert!(
            agents.contains(lean_ctx::core::rules_canonical::AGENTS_BLOCK_START),
            "AGENTS.md keeps the lean-ctx block: {agents}"
        );
    }

    /// GH #2335: with `[setup] auto_update_mcp = false` (read from the config
    /// file) the Codex install still writes hooks.json and enables
    /// `[features] hooks`, but adds no `[mcp_servers.lean-ctx]` entry and leaves
    /// the user's own config untouched otherwise; `true` keeps adding it.
    #[test]
    fn codex_install_honours_auto_update_mcp() {
        let _env_lock = lean_ctx::core::data_dir::test_env_lock();
        for (flag, expect_mcp) in [("false", false), ("true", true)] {
            let tmp = tempfile::tempdir().expect("temp home");
            let home = tmp.path();
            let codex_home = home.join(".codex");
            std::fs::create_dir_all(&codex_home).unwrap();
            let user_config = "model = \"o4\"\n\n[mcp_servers.other]\ncommand = \"other\"\n";
            std::fs::write(codex_home.join("config.toml"), user_config).unwrap();
            let config_dir = home.join("lean-ctx-config");
            std::fs::create_dir_all(&config_dir).unwrap();
            std::fs::write(
                config_dir.join("config.toml"),
                format!("[setup]\nauto_update_mcp = {flag}\n"),
            )
            .unwrap();
            let _home_guard =
                lean_ctx::test_env::EnvVarGuard::set("HOME", home.to_string_lossy().as_ref());
            let _codex_guard = lean_ctx::test_env::EnvVarGuard::set(
                "CODEX_HOME",
                codex_home.to_string_lossy().as_ref(),
            );
            let _config_guard = lean_ctx::test_env::EnvVarGuard::set(
                "LEAN_CTX_CONFIG_DIR",
                config_dir.to_string_lossy().as_ref(),
            );

            assert!(super::install_codex_hook_config(&codex_home), "{flag}");

            assert!(codex_home.join("hooks.json").exists(), "{flag}: hooks.json");
            let config = std::fs::read_to_string(codex_home.join("config.toml")).unwrap();
            assert!(
                config.contains("hooks = true"),
                "{flag}: hooks must still be enabled: {config}"
            );
            assert!(
                config.contains("[mcp_servers.other]") && config.contains("model = \"o4\""),
                "{flag}: user config must survive: {config}"
            );
            assert_eq!(
                config.contains("[mcp_servers.lean-ctx]"),
                expect_mcp,
                "auto_update_mcp = {flag}: {config}"
            );
        }
    }

    /// GH #2335: the explicit seam leaves a hand-managed lean-ctx entry
    /// byte-for-byte alone when MCP registration is off (no args/timeout
    /// upgrade), while `true` still normalises it.
    #[test]
    fn codex_install_without_mcp_registration_keeps_manual_entry() {
        let _iso = lean_ctx::core::data_dir::isolated_data_dir();
        let tmp = tempfile::tempdir().expect("temp codex dir");
        let codex_dir = tmp.path();
        let manual = "[mcp_servers.lean-ctx]\ncommand = \"/opt/custom/lean-ctx\"\n";
        let _codex_guard = lean_ctx::test_env::EnvVarGuard::set(
            "CODEX_HOME",
            codex_dir.to_string_lossy().as_ref(),
        );
        std::fs::write(codex_dir.join("config.toml"), manual).unwrap();

        super::install_codex_hook_config_with(codex_dir, false);
        let config = std::fs::read_to_string(codex_dir.join("config.toml")).unwrap();
        assert!(
            config.starts_with(manual) && !config.contains("tool_timeout_sec"),
            "manual entry must stay untouched: {config}"
        );
        assert!(config.contains("hooks = true"), "{config}");

        super::install_codex_hook_config_with(codex_dir, true);
        let config = std::fs::read_to_string(codex_dir.join("config.toml")).unwrap();
        assert!(
            config.contains("tool_timeout_sec") && config.contains("/opt/custom/lean-ctx"),
            "registration on refreshes the entry, keeping the custom command: {config}"
        );
    }

    /// Minimal env block (data dir only) for the config-rewrite tests that do
    /// not exercise project-root/extra-roots propagation.
    fn data_dir_pairs() -> Vec<(String, String)> {
        vec![(
            "LEAN_CTX_DATA_DIR".to_string(),
            "/Users/user/.lean-ctx".to_string(),
        )]
    }

    #[test]
    fn upsert_replaces_legacy_codex_rewrite_but_keeps_custom_hooks() {
        let mut input = json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [{
                            "type": "command",
                            "command": "/opt/homebrew/bin/lean-ctx hook rewrite",
                            "timeout": 15
                        }]
                    },
                    {
                        "matcher": "Bash",
                        "hooks": [{
                            "type": "command",
                            "command": "echo keep-me",
                            "timeout": 5
                        }]
                    }
                ],
                "SessionStart": [
                    {
                        "matcher": "startup|resume|clear",
                        "hooks": [{
                            "type": "command",
                            "command": "lean-ctx hook codex-session-start",
                            "timeout": 15
                        }]
                    }
                ],
                "PostToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [{
                            "type": "command",
                            "command": "echo keep-post",
                            "timeout": 5
                        }]
                    }
                ]
            }
        });

        let changed = upsert_lean_ctx_codex_hook_entries(
            &mut input,
            "lean-ctx hook codex-session-start",
            "lean-ctx hook codex-pretooluse",
        );
        assert!(changed, "legacy hooks should be migrated");

        let pre_tool_use = input["hooks"]["PreToolUse"]
            .as_array()
            .expect("PreToolUse array should remain");
        assert_eq!(pre_tool_use.len(), 3, "custom hook should be preserved");
        assert_eq!(
            pre_tool_use[0]["hooks"][0]["command"].as_str(),
            Some("echo keep-me")
        );
        assert_eq!(
            pre_tool_use[1]["hooks"][0]["command"].as_str(),
            Some("lean-ctx hook codex-pretooluse")
        );
        assert_eq!(
            pre_tool_use[1]["matcher"].as_str(),
            Some("Bash|Read|Grep|Glob"),
            "the Codex installer must register native file tool coverage"
        );
        assert_eq!(
            pre_tool_use[2]["matcher"].as_str(),
            Some("apply_patch|Edit|Write"),
            "the Codex installer must guard native writes"
        );
        assert_eq!(
            pre_tool_use[2]["hooks"][0]["command"].as_str(),
            Some("lean-ctx hook write-guard")
        );
        assert_eq!(
            input["hooks"]["SessionStart"][0]["hooks"][0]["command"].as_str(),
            Some("lean-ctx hook codex-session-start")
        );
        assert_eq!(
            input["hooks"]["PostToolUse"][0]["hooks"][0]["command"].as_str(),
            Some("echo keep-post")
        );
    }

    #[test]
    fn ignores_non_lean_ctx_codex_entries() {
        let custom = json!({
            "matcher": "Bash",
            "hooks": [{
                "type": "command",
                "command": "echo keep-me",
                "timeout": 5
            }]
        });
        assert!(
            !crate::hooks::support::is_lean_ctx_codex_managed_entry("PreToolUse", &custom),
            "custom Codex hooks must be preserved"
        );
    }

    #[test]
    fn legacy_cleanup_preserves_custom_wrappers_and_shell_mentions() {
        for command in [
            "/custom/lean-ctx-wrapper hook rewrite",
            "/custom/lean-ctx-wrapper hook deny",
            "echo lean-ctx hook rewrite",
            "\"echo\" \"/custom/lean-ctx\" hook rewrite",
        ] {
            let flat = json!({"command": command});
            let grouped = json!({"matcher": "Bash", "hooks": [{"command": command}]});
            for entry in [flat, grouped] {
                assert!(
                    !crate::hooks::support::is_lean_ctx_codex_managed_entry("PreToolUse", &entry),
                    "custom command must remain: {command}"
                );
            }
        }
        for command in ["lean-ctx hook deny", "/old/lean-ctx hook rewrite"] {
            assert!(crate::hooks::support::is_lean_ctx_codex_managed_entry(
                "PreToolUse",
                &json!({"command": command})
            ));
        }
    }

    #[test]
    fn refresh_removes_stale_binaries_and_preserves_shared_custom_hooks() {
        let mut input = json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Bash|Read|Grep|Glob",
                    "hooks": [
                        {"command": "/private/tmp/leanctx-check/lean-ctx hook codex-pretooluse"},
                        {"command": "echo keep-pre"},
                        {"command": "/custom/guard hook codex-pretooluse"}
                    ]
                }],
                "SessionStart": [{
                    "matcher": "startup|resume|clear",
                    "hooks": [
                        {"command": "/private/tmp/leanctx-check/lean-ctx hook codex-session-start"},
                        {"command": "echo keep-session"},
                        {"command": "/custom/guard hook codex-session-start"}
                    ]
                }]
            }
        });
        let session = "/current/lean-ctx hook codex-session-start";
        let pretool = "/current/lean-ctx hook codex-pretooluse";
        assert!(upsert_lean_ctx_codex_hook_entries(
            &mut input, session, pretool
        ));
        for (event, custom, current) in [
            ("PreToolUse", "echo keep-pre", pretool),
            ("SessionStart", "echo keep-session", session),
        ] {
            let commands: Vec<_> = input["hooks"][event]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|entry| entry["hooks"].as_array().unwrap())
                .map(|hook| hook["command"].as_str().unwrap())
                .collect();
            let guard = if event == "PreToolUse" {
                "/custom/guard hook codex-pretooluse"
            } else {
                "/custom/guard hook codex-session-start"
            };
            let mut expected = vec![custom, guard, current];
            if event == "PreToolUse" {
                expected.push("/current/lean-ctx hook write-guard");
            }
            assert_eq!(commands, expected);
        }
        assert!(!upsert_lean_ctx_codex_hook_entries(
            &mut input, session, pretool
        ));
    }

    #[test]
    fn detects_managed_codex_session_start_entry() {
        let managed = json!({
            "matcher": "startup|resume|clear",
            "hooks": [{
                "type": "command",
                "command": "/opt/homebrew/bin/lean-ctx hook codex-session-start",
                "timeout": 15
            }]
        });
        assert!(crate::hooks::support::is_lean_ctx_codex_managed_entry(
            "SessionStart",
            &managed
        ));
    }

    #[test]
    fn ensure_codex_hooks_enabled_updates_existing_features_flag() {
        let input = "\
[features]
other = true
codex_hooks = false

[mcp_servers.other]
command = \"other\"
";

        let output =
            ensure_codex_hooks_enabled(input).expect("codex_hooks=false should be migrated");

        assert!(output.contains("[features]\nother = true\nhooks = true\n"));
        assert!(!output.contains("codex_hooks = false"));
    }

    #[test]
    fn ensure_codex_hooks_enabled_moves_stray_assignment_into_features_section() {
        let input = "\
[features]
other = true

[mcp_servers.lean-ctx]
command = \"lean-ctx\"
codex_hooks = true
";

        let output = ensure_codex_hooks_enabled(input)
            .expect("stray codex_hooks assignment should be normalized");

        assert!(output.contains("[features]\nother = true\nhooks = true\n"));
        assert_eq!(output.matches("hooks = true").count(), 1);
        assert!(!output.contains("[mcp_servers.lean-ctx]\ncommand = \"lean-ctx\"\nhooks = true"));
    }

    #[test]
    fn ensure_codex_hooks_enabled_adds_features_section_when_missing() {
        let input = "\
[mcp_servers.lean-ctx]
command = \"lean-ctx\"
";

        let output =
            ensure_codex_hooks_enabled(input).expect("missing features section should be added");

        assert!(output.ends_with("\n[features]\nhooks = true\n"));
    }

    #[test]
    fn codex_docs_steer_to_reliable_mcp_path_without_false_hook_claim() {
        // GH #1526 follow-up: install_codex_instruction_docs branches on
        // rules_injection now — pin Shared under the env lock so the
        // off-mode regression test cannot poison this one in parallel.
        let _lock = lean_ctx::core::data_dir::test_env_lock();
        lean_ctx::test_env::set_var("LEAN_CTX_RULES_INJECTION", "shared");
        let tmp = std::env::temp_dir().join("lean-ctx-test-codex-desktop-note");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        crate::hooks::support::install_codex_instruction_docs(&tmp);

        let lean_ctx_md = std::fs::read_to_string(tmp.join("LEAN-CTX.md")).unwrap();
        assert!(
            lean_ctx_md.contains("ctx_shell") && lean_ctx_md.contains("ctx_read"),
            "LEAN-CTX.md must steer the agent to the MCP tools"
        );
        // Regression guard for #350: never assert as fact that Desktop/Cloud hooks
        // do not run — they can (gated by trust via /hooks, varies by version).
        let normalized = lean_ctx_md.replace('\n', " ");
        assert!(
            !normalized.contains("hooks do not run")
                && !normalized.contains("no automatic compression"),
            "LEAN-CTX.md must not make the false blanket claim that Codex Desktop hooks never run (#350)"
        );

        let agents_md = std::fs::read_to_string(tmp.join("AGENTS.md")).unwrap();
        assert!(
            agents_md.contains("ctx_shell") && agents_md.contains("ctx_search"),
            "AGENTS.md block must steer to the reliable MCP tools"
        );
        let agents_norm = agents_md.replace('\n', " ");
        assert!(
            !agents_norm.contains("hooks do not run"),
            "AGENTS.md must not claim Codex hooks never run (#350)"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn install_codex_docs_preserves_existing_user_instructions() {
        // GH #1526 follow-up: install_codex_instruction_docs branches on
        // rules_injection now — pin Shared under the env lock so the
        // off-mode regression test cannot poison this one in parallel.
        let _lock = lean_ctx::core::data_dir::test_env_lock();
        lean_ctx::test_env::set_var("LEAN_CTX_RULES_INJECTION", "shared");
        let tmp = std::env::temp_dir().join("lean-ctx-test-codex-preserve");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let agents_md = tmp.join("AGENTS.md");
        let user_content = "# My Custom Instructions\n\nDo not change my codebase style.\n\n## Rules\n- Always use tabs\n- No semicolons\n";
        std::fs::write(&agents_md, user_content).unwrap();

        crate::hooks::support::install_codex_instruction_docs(&tmp);

        let result = std::fs::read_to_string(&agents_md).unwrap();
        assert!(
            result.contains("My Custom Instructions"),
            "user content must be preserved"
        );
        assert!(
            result.contains("Always use tabs"),
            "user rules must be preserved"
        );
        assert!(
            result.contains(lean_ctx::core::rules_canonical::AGENTS_BLOCK_START),
            "lean-ctx block must be appended"
        );
        let expected_ref = tmp.join("LEAN-CTX.md").display().to_string();
        assert!(
            result.contains(&expected_ref),
            "lean-ctx reference must use codex_dir path"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn install_codex_docs_updates_only_marked_block() {
        // GH #1526 follow-up: install_codex_instruction_docs branches on
        // rules_injection now — pin Shared under the env lock so the
        // off-mode regression test cannot poison this one in parallel.
        let _lock = lean_ctx::core::data_dir::test_env_lock();
        lean_ctx::test_env::set_var("LEAN_CTX_RULES_INJECTION", "shared");
        let tmp = std::env::temp_dir().join("lean-ctx-test-codex-marked");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let agents_md = tmp.join("AGENTS.md");
        let content_with_block = format!(
            "# My Instructions\n\nCustom rule here.\n\n{}\n## lean-ctx\n\n@OLD-LEAN-CTX.md\n{}\n\n## Other Section\nKeep this.\n",
            lean_ctx::core::rules_canonical::AGENTS_BLOCK_START,
            lean_ctx::core::rules_canonical::AGENTS_BLOCK_END,
        );
        std::fs::write(&agents_md, content_with_block).unwrap();

        crate::hooks::support::install_codex_instruction_docs(&tmp);

        let result = std::fs::read_to_string(&agents_md).unwrap();
        assert!(
            result.contains("Custom rule here."),
            "user content before block preserved"
        );
        assert!(
            result.contains("Other Section"),
            "user content after block preserved"
        );
        let expected_ref = tmp.join("LEAN-CTX.md").display().to_string();
        assert!(
            result.contains(&expected_ref),
            "block updated to current reference"
        );
        assert!(
            !result.contains("OLD-LEAN-CTX"),
            "old block content replaced"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ensure_mcp_server_adds_section_when_missing() {
        let input = "[features]\ncodex_hooks = true\n";
        let result = ensure_codex_mcp_server(input, "lean-ctx", &data_dir_pairs())
            .expect("should add MCP section");
        assert!(result.contains("[mcp_servers.lean-ctx]"));
        assert!(result.contains("command = \"lean-ctx\""));
        assert!(result.contains("args = [\"mcp\"]"));
        assert!(result.contains("[features]\ncodex_hooks = true\n"));
    }

    #[test]
    fn ensure_mcp_server_noop_when_already_complete() {
        // Parent + args + timeouts + an env block already carrying every desired
        // key: the upsert must be a true no-op (no churn on every session start).
        let input = "[mcp_servers.lean-ctx]\ncommand = \"lean-ctx\"\nargs = [\"mcp\"]\n\
                     startup_timeout_sec = 30\ntool_timeout_sec = 120\n\n\
                     [mcp_servers.lean-ctx.env]\nLEAN_CTX_DATA_DIR = \"/Users/user/.lean-ctx\"\n";
        assert!(
            ensure_codex_mcp_server(input, "lean-ctx", &data_dir_pairs()).is_none(),
            "should not modify config when MCP section already has all keys"
        );
    }

    #[test]
    fn ensure_mcp_server_upgrades_empty_args_to_mcp() {
        let input = "[mcp_servers.lean-ctx]\ncommand = \"lean-ctx\"\nargs = []\n\
                     startup_timeout_sec = 30\ntool_timeout_sec = 120\n\n\
                     [mcp_servers.lean-ctx.env]\nLEAN_CTX_DATA_DIR = \"/Users/user/.lean-ctx\"\n";
        let result = ensure_codex_mcp_server(input, "lean-ctx", &data_dir_pairs())
            .expect("should upgrade empty args to ['mcp']");
        assert!(result.contains("args = [\"mcp\"]"));
    }

    #[test]
    fn ensure_mcp_server_adds_timeouts() {
        let input = "[mcp_servers.lean-ctx]\ncommand = \"lean-ctx\"\nargs = [\"mcp\"]\n";
        let result = ensure_codex_mcp_server(input, "lean-ctx", &data_dir_pairs())
            .expect("should add timeouts");
        assert!(
            result.contains("startup_timeout_sec = 30"),
            "must set startup_timeout_sec"
        );
        assert!(
            result.contains("tool_timeout_sec = 120"),
            "must set tool_timeout_sec"
        );
    }

    #[test]
    fn ensure_mcp_server_preserves_existing_sections() {
        let input = "[mcp_servers.other]\ncommand = \"other\"\n";
        let result = ensure_codex_mcp_server(input, "/usr/bin/lean-ctx", &data_dir_pairs())
            .expect("should add lean-ctx section");
        assert!(result.contains("[mcp_servers.other]"));
        assert!(result.contains("[mcp_servers.lean-ctx]"));
        assert!(result.contains("command = \"/usr/bin/lean-ctx\""));
    }

    #[test]
    fn ensure_mcp_server_inserts_before_orphaned_env_subtable() {
        let input = "\
[mcp_servers.lean-ctx.env]
LEAN_CTX_DATA_DIR = \"/Users/user/.lean-ctx\"
";
        let result = ensure_codex_mcp_server(input, "/usr/local/bin/lean-ctx", &data_dir_pairs())
            .expect("should insert parent section before orphaned env");
        let parent_pos = result
            .find("[mcp_servers.lean-ctx]")
            .expect("parent section must exist");
        let env_pos = result
            .find("[mcp_servers.lean-ctx.env]")
            .expect("env sub-table must be preserved");
        assert!(
            parent_pos < env_pos,
            "parent section must come before env sub-table"
        );
        assert!(result.contains("command = \"/usr/local/bin/lean-ctx\""));
        assert!(result.contains("LEAN_CTX_DATA_DIR"));
        assert_eq!(
            result.matches("[mcp_servers.lean-ctx.env]").count(),
            1,
            "must not duplicate the env table (would be invalid TOML)"
        );
    }

    #[test]
    fn ensure_mcp_server_handles_issue_189_scenario() {
        let input = "\
source = \"/Users/user/.cache/codex-runtimes/codex-primary-runtime/plugins/openai-primary-runtime\"
source_type = \"local\"

[mcp_servers.lean-ctx.env]
LEAN_CTX_DATA_DIR = \"/Users/user/.lean-ctx\"
";
        let result = ensure_codex_mcp_server(input, "/usr/local/bin/lean-ctx", &data_dir_pairs())
            .expect("should fix orphaned config from issue #189");
        assert!(result.contains("[mcp_servers.lean-ctx]\n"));
        assert!(result.contains("command = \"/usr/local/bin/lean-ctx\""));
        assert!(result.contains("[mcp_servers.lean-ctx.env]"));
        assert!(result.contains("LEAN_CTX_DATA_DIR"));

        let parent_pos = result.find("[mcp_servers.lean-ctx]\n").unwrap();
        let env_pos = result.find("[mcp_servers.lean-ctx.env]").unwrap();
        assert!(parent_pos < env_pos);
        assert_eq!(
            result.matches("[mcp_servers.lean-ctx.env]").count(),
            1,
            "issue #189 fix must merge into one env table, not duplicate it"
        );
        // Original sibling content must survive the normalization.
        assert!(result.contains("source_type = \"local\""));
    }

    #[test]
    fn ensure_mcp_server_quotes_windows_backslash_paths() {
        let input = "[features]\ncodex_hooks = true\n";
        let win_path = r"C:\Users\Foo\AppData\Roaming\npm\lean-ctx.cmd";
        let result = ensure_codex_mcp_server(input, win_path, &data_dir_pairs())
            .expect("should add MCP section");
        // Quote style is the TOML editor's concern; what matters is that the
        // backslash path round-trips to exactly the same string and stays valid.
        let doc = result
            .parse::<toml_edit::DocumentMut>()
            .expect("output must be valid TOML");
        assert_eq!(
            doc["mcp_servers"]["lean-ctx"]["command"].as_str(),
            Some(win_path),
            "Windows backslash path must round-trip exactly: {result}"
        );
    }

    #[test]
    fn ensure_mcp_server_does_not_match_similarly_named_section() {
        let input = "\
[mcp_servers.lean-ctx-other]
command = \"other\"
";
        let result = ensure_codex_mcp_server(input, "lean-ctx", &data_dir_pairs())
            .expect("should add lean-ctx section despite similarly-named section");
        assert!(result.contains("[mcp_servers.lean-ctx]\n"));
        assert!(result.contains("[mcp_servers.lean-ctx-other]"));
    }

    #[test]
    fn ensure_mcp_server_heals_a_global_project_pin() {
        // A pre-fix install pinned the installing session's project into the
        // user-global Codex config, so every later session — in any repo —
        // bound to that project. The refresh must drop the pin (and nothing
        // else), and a second pass must be a no-op.
        let input = "[mcp_servers.lean-ctx]\ncommand = \"lean-ctx\"\nargs = [\"mcp\"]\n\n\
                     [mcp_servers.lean-ctx.env]\n\
                     LEAN_CTX_EXTRA_ROOTS = \"/work/other\"\n\
                     LEAN_CTX_PROJECT_ROOT = \"/work/main\"\n\
                     LEAN_CTX_QUIET = \"1\"\n";

        let result = ensure_codex_mcp_server(input, "lean-ctx", &data_dir_pairs())
            .expect("a pinned project must be healed");
        assert_eq!(result.matches("[mcp_servers.lean-ctx]").count(), 1);
        let doc = result
            .parse::<toml_edit::DocumentMut>()
            .expect("output must be valid TOML");
        let env = &doc["mcp_servers"]["lean-ctx"]["env"];
        assert!(env.get("LEAN_CTX_PROJECT_ROOT").is_none(), "{result}");
        assert!(env.get("LEAN_CTX_EXTRA_ROOTS").is_none(), "{result}");
        assert_eq!(env["LEAN_CTX_QUIET"].as_str(), Some("1"));

        assert!(
            ensure_codex_mcp_server(&result, "lean-ctx", &data_dir_pairs()).is_none(),
            "heal must be idempotent"
        );
    }

    #[test]
    fn observe_refresh_preserves_custom_handlers_and_replaces_stale_owned_commands() {
        let custom = serde_json::json!({
            "matcher": "custom-event",
            "hooks": [{"type": "command", "command": "/custom/guard hook observe", "timeout": 99}]
        });
        let mut root = serde_json::json!({"hooks": {}});
        for event in ["PostToolUse", "SessionStart", "SessionEnd"] {
            root["hooks"][event] = serde_json::json!([
                custom.clone(),
                {"matcher": ".*", "hooks": [{"type": "command", "command": "/old/lean-ctx hook observe", "timeout": 99}]}
            ]);
        }
        root["hooks"]["SessionStart"].as_array_mut().unwrap().push(serde_json::json!({
            "matcher": "startup|resume|clear",
            "hooks": [{"type": "command", "command": "/current/lean-ctx hook codex-session-start"}]
        }));
        let command = "/current/lean-ctx hook observe";
        assert!(ensure_codex_observe_hooks(&mut root, command));
        for event in ["PostToolUse", "SessionStart", "SessionEnd"] {
            let entries = root["hooks"][event].as_array().unwrap();
            assert_eq!(
                entries[0], custom,
                "custom {event} handler must stay intact"
            );
            let commands: Vec<_> = entries
                .iter()
                .flat_map(|entry| entry["hooks"].as_array().unwrap())
                .map(|hook| hook["command"].as_str().unwrap())
                .collect();
            assert_eq!(
                commands.iter().filter(|value| **value == command).count(),
                1
            );
            assert!(!commands.contains(&"/old/lean-ctx hook observe"));
        }
        assert!(!ensure_codex_observe_hooks(&mut root, command));
    }

    #[test]
    fn observe_merges_into_existing_session_start_entry() {
        let mut root = serde_json::json!({
            "hooks": {
                "SessionStart": [{
                    "matcher": "startup|resume|clear",
                    "hooks": [{
                        "type": "command",
                        "command": "/bin/lean-ctx hook codex-session-start",
                        "timeout": 15
                    }]
                }]
            }
        });
        let changed = ensure_codex_observe_hooks(&mut root, "/bin/lean-ctx hook observe");
        assert!(changed);
        let entries = root["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(entries.len(), 1, "must be single entry, not two");
        let hooks = entries[0]["hooks"].as_array().unwrap();
        assert_eq!(hooks.len(), 2, "session-start + observe in one entry");
        assert!(hooks[1]["command"].as_str().unwrap().contains("observe"));
        assert_eq!(hooks[1]["timeout"].as_u64(), Some(4));
    }

    #[test]
    fn observe_creates_new_entry_when_no_lean_ctx_exists() {
        let mut root = serde_json::json!({ "hooks": {} });
        let changed = ensure_codex_observe_hooks(&mut root, "/bin/lean-ctx hook observe");
        assert!(changed);
        let entries = root["hooks"]["PostToolUse"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0]["matcher"].as_str().unwrap(),
            "Write|Edit|MultiEdit|StrReplace|str_replace_editor|edit_file|str_replace|replace_in_file|create_file|write_file|apply_patch"
        );
        assert_eq!(entries[0]["hooks"][0]["timeout"].as_u64(), Some(4));
    }

    #[test]
    fn observe_tightens_legacy_universal_post_tool_hook() {
        let mut root = serde_json::json!({
            "hooks": {
                "PostToolUse": [{
                    "matcher": ".*",
                    "hooks": [{
                        "type": "command",
                        "command": "/bin/lean-ctx hook observe",
                        "timeout": 5
                    }]
                }]
            }
        });

        assert!(ensure_codex_observe_hooks(
            &mut root,
            "/bin/lean-ctx hook observe"
        ));
        let entry = &root["hooks"]["PostToolUse"][0];
        assert_eq!(
            entry["matcher"].as_str(),
            Some(
                "Write|Edit|MultiEdit|StrReplace|str_replace_editor|edit_file|str_replace|replace_in_file|create_file|write_file|apply_patch"
            )
        );
        assert_eq!(entry["hooks"][0]["timeout"].as_u64(), Some(4));
    }

    #[test]
    fn observe_writes_codex_compatible_session_end_timeout() {
        let mut root = serde_json::json!({ "hooks": {} });
        assert!(ensure_codex_observe_hooks(
            &mut root,
            "/bin/lean-ctx hook observe"
        ));
        assert_eq!(
            root["hooks"]["SessionEnd"][0]["hooks"][0]["timeout"].as_u64(),
            Some(3)
        );
    }

    #[test]
    fn observe_standalone_migrated_into_lean_ctx_entry() {
        // Reproduces the bug: observe exists as a separate entry from
        // codex-session-start, causing duplicate "hook: SessionStart" logs.
        let mut root = serde_json::json!({
            "hooks": {
                "SessionStart": [
                    {
                        "matcher": ".*",
                        "hooks": [{
                            "type": "command",
                            "command": "/bin/lean-ctx hook observe",
                            "timeout": 5
                        }]
                    },
                    {
                        "matcher": "startup|resume|clear",
                        "hooks": [{
                            "type": "command",
                            "command": "/bin/lean-ctx hook codex-session-start",
                            "timeout": 15
                        }]
                    }
                ]
            }
        });
        let changed = ensure_codex_observe_hooks(&mut root, "/bin/lean-ctx hook observe");
        assert!(changed, "migration must report a change");
        let entries = root["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(
            entries.len(),
            1,
            "standalone must be removed, leaving 1 entry"
        );
        let hooks = entries[0]["hooks"].as_array().unwrap();
        assert_eq!(
            hooks.len(),
            2,
            "session-start + observe merged in one entry"
        );
        assert!(
            hooks.iter().any(|h| h["command"]
                .as_str()
                .unwrap()
                .contains("codex-session-start")),
            "must keep codex-session-start"
        );
        assert!(
            hooks
                .iter()
                .any(|h| h["command"].as_str().unwrap().contains("hook observe")),
            "must keep observe"
        );
    }
}
