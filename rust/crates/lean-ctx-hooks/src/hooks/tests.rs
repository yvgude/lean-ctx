// SPDX-License-Identifier: Apache-2.0
//! Tests for hook installation, path bridging and MCP registration.

#[allow(clippy::wildcard_imports)]
use super::*;

#[test]
fn refresh_covers_every_hybrid_agent() {
    // Every Hybrid agent must be in exactly one of the two sets, so a newly
    // added agent can never silently skip the post-update hook refresh.
    for agent in HYBRID_AGENTS {
        let refreshed = REFRESHABLE_HOOK_AGENTS.contains(agent);
        let exempt = REFRESH_EXEMPT_HYBRID_AGENTS.contains(agent);
        assert!(
            refreshed ^ exempt,
            "hybrid agent `{agent}` must be either refreshed or explicitly exempt (exactly one)"
        );
    }
}

#[test]
fn refresh_sets_reference_only_hybrid_agents() {
    for agent in REFRESHABLE_HOOK_AGENTS {
        assert!(
            HYBRID_AGENTS.contains(agent),
            "refreshable agent `{agent}` is not a Hybrid agent"
        );
    }
    for agent in REFRESH_EXEMPT_HYBRID_AGENTS {
        assert!(
            HYBRID_AGENTS.contains(agent),
            "exempt agent `{agent}` is not a Hybrid agent (stale exemption?)"
        );
    }
}

#[test]
fn qodercli_is_configured_for_hybrid_hooks() {
    assert!(HYBRID_AGENTS.contains(&"qodercli"));
    assert!(!REPLACE_AGENTS.contains(&"qodercli"));
}

#[test]
fn omp_is_supported_as_native_mcp_and_rules_integration() {
    assert!(HYBRID_AGENTS.contains(&"omp"));
    assert!(!REPLACE_AGENTS.contains(&"omp"));
    assert!(REFRESH_EXEMPT_HYBRID_AGENTS.contains(&"omp"));
    assert!(!REFRESHABLE_HOOK_AGENTS.contains(&"omp"));
    // `init --agent omp` / `wrap omp` must recognise the key.
    assert!(is_supported_agent("omp"));
    // OMP installs no hook artifacts, so detection must stay false (and thus
    // idempotent) even for a home that already has an OMP agent dir.
    let tmp = unique_tmp_dir("leanctx_omp_hooks");
    std::fs::create_dir_all(tmp.join(".omp/agent")).unwrap();
    assert!(!hooks_installed_for("omp", &tmp));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn qodercli_hooks_are_eligible_for_refresh() {
    assert!(REFRESHABLE_HOOK_AGENTS.contains(&"qodercli"));
    assert!(!REFRESH_EXEMPT_HYBRID_AGENTS.contains(&"qodercli"));
}

#[test]
fn qodercli_hook_detection_uses_shared_settings_file() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = tmp.path().join(".qoder/settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();

    std::fs::write(&settings, "{\"hooks\":{\"lean-ctx\":true}}").unwrap();
    assert!(hooks_installed_for("qodercli", tmp.path()));

    std::fs::write(&settings, "{\"hooks\":{}}").unwrap();
    assert!(!hooks_installed_for("qodercli", tmp.path()));
}

#[test]
fn runtime_hook_refresh_does_not_write_rule_files() {
    let _env_lock = lean_ctx::core::data_dir::test_env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let copilot_home = home.join(".copilot");

    std::fs::create_dir_all(&codex_home).unwrap();

    let _home_guard = lean_ctx::test_env::EnvVarGuard::set("HOME", home.to_string_lossy().as_ref());
    let _profile_guard =
        lean_ctx::test_env::EnvVarGuard::set("USERPROFILE", home.to_string_lossy().as_ref());

    let _codex_guard =
        lean_ctx::test_env::EnvVarGuard::set("CODEX_HOME", codex_home.to_string_lossy().as_ref());

    let _copilot_guard = lean_ctx::test_env::EnvVarGuard::set(
        "COPILOT_HOME",
        copilot_home.to_string_lossy().as_ref(),
    );

    install_codex_runtime_hook();

    assert!(
        codex_home.join("hooks.json").exists(),
        "Codex runtime refresh must install hooks.json"
    );

    assert!(
        !codex_home.join("instructions.md").exists(),
        "Codex runtime refresh must not write instructions.md"
    );

    assert!(
        !codex_home.join("LEAN-CTX.md").exists(),
        "Codex runtime refresh must not write LEAN-CTX.md"
    );

    assert!(
        !codex_home.join("AGENTS.md").exists(),
        "Codex runtime refresh must not write AGENTS.md"
    );

    install_copilot_runtime_hook(true);

    assert!(
        copilot_home.join("hooks/hooks.json").exists(),
        "Copilot runtime refresh must install hooks"
    );

    assert!(
        !copilot_home.join("instructions.md").exists(),
        "Copilot runtime refresh must not write instructions.md"
    );

    install_qoder_runtime_hook_with_mode(HookMode::Hybrid);

    assert!(
        home.join(".qoder/settings.json").exists(),
        "Qoder runtime refresh must install hook config"
    );

    assert!(
        !home.join(".qoder/rules/lean-ctx.md").exists(),
        "Qoder runtime refresh must not write rule files"
    );
}

#[test]
fn explicit_hook_policy_respects_absolute_rules_off() {
    let _env_lock = lean_ctx::core::data_dir::test_env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let copilot_home = home.join(".copilot");

    let _home_guard = lean_ctx::test_env::EnvVarGuard::set("HOME", home.to_string_lossy().as_ref());
    let _profile_guard =
        lean_ctx::test_env::EnvVarGuard::set("USERPROFILE", home.to_string_lossy().as_ref());
    let _copilot_guard = lean_ctx::test_env::EnvVarGuard::set(
        "COPILOT_HOME",
        copilot_home.to_string_lossy().as_ref(),
    );
    let _rules_guard = lean_ctx::test_env::EnvVarGuard::set("LEAN_CTX_RULES_INJECTION", "off");

    install_agent_hook_respecting_rules_off("copilot", true, HookMode::Hybrid);

    assert!(
        copilot_home.join("hooks/hooks.json").exists(),
        "absolute off must retain the functional Copilot runtime hook"
    );
    assert!(
        !home.join(".copilot/instructions.md").exists(),
        "explicit setup/repair must not recreate Copilot steering under rules_injection=off"
    );
}

#[test]
fn explicit_hook_policy_keeps_auto_false_overrideable() {
    let _env_lock = lean_ctx::core::data_dir::test_env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let config_dir = home.join("lean-ctx-config");

    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[setup]\nauto_inject_rules = false\nauto_update_mcp = false\n",
    )
    .unwrap();

    let _home_guard = lean_ctx::test_env::EnvVarGuard::set("HOME", home.to_string_lossy().as_ref());
    let _profile_guard =
        lean_ctx::test_env::EnvVarGuard::set("USERPROFILE", home.to_string_lossy().as_ref());
    let _config_guard = lean_ctx::test_env::EnvVarGuard::set(
        "LEAN_CTX_CONFIG_DIR",
        config_dir.to_string_lossy().as_ref(),
    );
    let _rules_guard = lean_ctx::test_env::EnvVarGuard::set("LEAN_CTX_RULES_INJECTION", "shared");

    install_agent_hook_respecting_rules_off("copilot", true, HookMode::Hybrid);

    assert!(
        home.join(".copilot/instructions.md").exists(),
        "an explicit setup/repair action may override setup.auto_inject_rules=false"
    );
}

// ── #555: .github/copilot-instructions.md ──────────────────────────────

#[test]
fn copilot_instructions_created_with_lean_ctx_block() {
    let _iso = lean_ctx::core::data_dir::isolated_data_dir();
    let tmp = tempfile::tempdir().unwrap();
    ensure_copilot_instructions(tmp.path());

    let path = tmp.path().join(".github/copilot-instructions.md");
    let content = std::fs::read_to_string(&path).expect("copilot-instructions.md created");
    assert!(content.contains(lean_ctx::core::rules_canonical::START_MARK));
    assert!(content.contains(lean_ctx::core::rules_canonical::END_MARK));
    assert!(content.contains("lean-ctx"));
}

#[test]
fn copilot_instructions_idempotent() {
    let _iso = lean_ctx::core::data_dir::isolated_data_dir();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".github/copilot-instructions.md");

    ensure_copilot_instructions(tmp.path());
    let first = std::fs::read_to_string(&path).unwrap();
    ensure_copilot_instructions(tmp.path());
    let second = std::fs::read_to_string(&path).unwrap();

    assert_eq!(first, second, "re-running must produce identical bytes");
    assert_eq!(
        first
            .matches(lean_ctx::core::rules_canonical::START_MARK)
            .count(),
        1,
        "exactly one lean-ctx block, no duplication"
    );
}

#[test]
fn copilot_instructions_preserve_user_content() {
    let _iso = lean_ctx::core::data_dir::isolated_data_dir();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".github/copilot-instructions.md");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "# House rules\n\nAlways write tests.\n").unwrap();

    ensure_copilot_instructions(tmp.path());
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(content.contains("# House rules"));
    assert!(content.contains("Always write tests."));
    assert!(content.contains(lean_ctx::core::rules_canonical::START_MARK));

    // Idempotent on a user-authored file as well.
    ensure_copilot_instructions(tmp.path());
    let again = std::fs::read_to_string(&path).unwrap();
    assert_eq!(content, again);
    assert_eq!(
        again
            .matches(lean_ctx::core::rules_canonical::START_MARK)
            .count(),
        1
    );
}

#[test]
fn copilot_instructions_block_is_removable() {
    // Mirrors the uninstall path: the marked block must be strippable while
    // user content survives.
    let _iso = lean_ctx::core::data_dir::isolated_data_dir();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".github/copilot-instructions.md");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "# House rules\n\nKeep it tidy.\n").unwrap();
    ensure_copilot_instructions(tmp.path());

    let content = std::fs::read_to_string(&path).unwrap();
    let cleaned = lean_ctx::marked_block::remove_content(
        &content,
        lean_ctx::core::rules_canonical::START_MARK,
        lean_ctx::core::rules_canonical::END_MARK,
    );
    assert!(!cleaned.contains(lean_ctx::core::rules_canonical::START_MARK));
    assert!(cleaned.contains("# House rules"));
}

#[test]
fn vscode_instruction_setting_set_when_absent_and_preserves() {
    let tmp = tempfile::tempdir().unwrap();
    let vscode = tmp.path().join(".vscode");
    std::fs::create_dir_all(&vscode).unwrap();
    let settings = vscode.join("settings.json");
    std::fs::write(&settings, "{\n  \"editor.fontSize\": 13\n}\n").unwrap();

    ensure_vscode_instruction_files_setting(tmp.path());
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(v["editor.fontSize"], 13);
    assert_eq!(
        v["github.copilot.chat.codeGeneration.useInstructionFiles"],
        true
    );
}

#[test]
fn vscode_instruction_setting_respects_explicit_user_value() {
    let tmp = tempfile::tempdir().unwrap();
    let vscode = tmp.path().join(".vscode");
    std::fs::create_dir_all(&vscode).unwrap();
    let settings = vscode.join("settings.json");
    std::fs::write(
        &settings,
        "{\n  \"github.copilot.chat.codeGeneration.useInstructionFiles\": false\n}\n",
    )
    .unwrap();

    ensure_vscode_instruction_files_setting(tmp.path());
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(
        v["github.copilot.chat.codeGeneration.useInstructionFiles"], false,
        "an explicit user value must not be overridden"
    );
}

#[test]
fn mcp_env_pairs_never_pin_the_installing_sessions_project() {
    // Agent MCP configs are user-global. Copying the installing process's
    // project scope in pinned one project for every later session (the #403
    // regression this replaces), so even a set env must not leak into them.
    let _iso = lean_ctx::core::data_dir::isolated_data_dir();
    lean_ctx::test_env::set_var("LEAN_CTX_PROJECT_ROOT", "/work/main");
    lean_ctx::test_env::set_var("LEAN_CTX_EXTRA_ROOTS", "/work/wt-a:/work/wt-b");

    let pairs = mcp_server_env_pairs();
    let keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
    for key in project_pins::PROJECT_SCOPED_ENV_KEYS {
        assert!(!keys.contains(key), "{key} must not be written: {keys:?}");
    }
    assert!(!keys.contains(&"LEAN_CTX_DATA_DIR"), "GH #408");
    assert!(mcp_server_env_json().as_object().unwrap().is_empty());

    lean_ctx::test_env::remove_var("LEAN_CTX_PROJECT_ROOT");
    lean_ctx::test_env::remove_var("LEAN_CTX_EXTRA_ROOTS");
}

#[test]
fn mcp_env_pairs_omit_roots_when_unset() {
    // No project context configured anywhere ⇒ no env vars are emitted: the
    // data dir is auto-detected (never pinned, GH #408) and we never write
    // empty/placeholder root keys into agent configs.
    let _iso = lean_ctx::core::data_dir::isolated_data_dir();
    lean_ctx::test_env::remove_var("LEAN_CTX_PROJECT_ROOT");
    lean_ctx::test_env::remove_var("LEAN_CTX_EXTRA_ROOTS");

    let pairs = mcp_server_env_pairs();
    let keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
    assert!(!keys.contains(&"LEAN_CTX_DATA_DIR"));
    assert!(!keys.contains(&"LEAN_CTX_PROJECT_ROOT"));
    assert!(!keys.contains(&"LEAN_CTX_EXTRA_ROOTS"));
}

// ── #708: portable hook-binary override for multi-machine synced configs ──

#[test]
fn hook_command_binary_honors_override_and_skips_msys_rewrite() {
    let _iso = lean_ctx::core::data_dir::isolated_data_dir();

    lean_ctx::test_env::set_var("LEAN_CTX_HOOK_BINARY", "$HOME/.local/bin/lean-ctx");
    assert_eq!(resolve_hook_command_binary(), "$HOME/.local/bin/lean-ctx");
    // The override is already the user's chosen shell form — never rewritten
    // into the MSYS `/c/…` form.
    assert_eq!(resolve_binary_path_for_bash(), "$HOME/.local/bin/lean-ctx");

    lean_ctx::test_env::remove_var("LEAN_CTX_HOOK_BINARY");
    // Without an override the #367 contract holds: resolved absolute path.
    assert!(std::path::Path::new(&resolve_hook_command_binary()).is_absolute());
    // MCP server entries always keep the absolute path — env-var forms would
    // break hosts that spawn the command without a shell.
    assert!(std::path::Path::new(&resolve_binary_path()).is_absolute());
}

#[test]
fn claude_settings_hooks_emit_override_verbatim_and_stay_idempotent() {
    let _iso = lean_ctx::core::data_dir::isolated_data_dir();
    lean_ctx::test_env::set_var(
        "LEAN_CTX_HOOK_BINARY",
        "$USERPROFILE/AppData/Roaming/npm/node_modules/lean-ctx-bin/bin/lean-ctx.exe",
    );
    let home = tempfile::tempdir().unwrap();

    install_claude_hook_config(home.path());

    let settings_path = home.path().join(".claude/settings.json");
    let settings = std::fs::read_to_string(&settings_path).expect("settings.json written");
    assert!(
        settings.contains(
            "$USERPROFILE/AppData/Roaming/npm/node_modules/lean-ctx-bin/bin/lean-ctx.exe hook rewrite"
        ),
        "hook command must carry the portable form verbatim: {settings}"
    );
    assert!(
        !settings.contains(&resolve_binary_path()),
        "no machine-absolute path may leak into the synced settings.json"
    );

    // Re-running with the same override is a no-op — the sync ping-pong #708
    // reported came from exactly this rewrite cycle.
    install_claude_hook_config(home.path());
    let after = std::fs::read_to_string(&settings_path).unwrap();
    assert_eq!(settings, after, "idempotent under a stable override");

    lean_ctx::test_env::remove_var("LEAN_CTX_HOOK_BINARY");
}

/// #1879: with `[setup] manage_hooks = false` the MCP-start refresh must leave a
/// hand-curated settings.json byte-identical; with the default it still heals.
#[test]
fn refresh_respects_manage_hooks_opt_out() {
    let iso = lean_ctx::core::data_dir::isolated_data_dir();
    let home = tempfile::tempdir().unwrap();
    let settings_path = home.path().join(".claude/settings.json");
    std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
    let curated = r#"{"hooks":{"PreToolUse":[{"matcher":"Read","hooks":[{"type":"command","command":"lean-ctx hook redirect"}]}]},"permissions":{"allow":[]}}"#;
    std::fs::write(&settings_path, curated).unwrap();
    let config_path = iso.path().join("config.toml");

    let old_home = std::env::var("HOME").ok();
    lean_ctx::test_env::set_var("HOME", home.path());

    std::fs::write(&config_path, "[setup]\nmanage_hooks = false\n").unwrap();
    refresh_installed_hooks();
    let opted_out = std::fs::read_to_string(&settings_path).unwrap();

    std::fs::write(&config_path, "[setup]\nmanage_hooks = true\n").unwrap();
    refresh_installed_hooks();
    let managed = std::fs::read_to_string(&settings_path).unwrap();

    match old_home {
        Some(h) => lean_ctx::test_env::set_var("HOME", h),
        None => lean_ctx::test_env::remove_var("HOME"),
    }

    assert_eq!(opted_out, curated, "opt-out must not touch settings.json");
    assert!(
        managed.contains("hook rewrite"),
        "default still refreshes: {managed}"
    );
}

/// The value status line (3.10.3) must reach installs that already exist: the
/// update/MCP-start refresh used to rewrite hooks only, so it never appeared.
#[test]
fn refresh_adds_the_value_status_line_to_an_existing_claude_install() {
    let _iso = lean_ctx::core::data_dir::isolated_data_dir();
    lean_ctx::test_env::remove_var("LEAN_CTX_VALUE_DISPLAY");
    let home = tempfile::tempdir().unwrap();
    install_claude_hook_config(home.path());
    let settings_path = home.path().join(".claude/settings.json");
    let before: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert!(
        before.get("statusLine").is_none(),
        "precondition: 3.10.3 state"
    );

    refresh_agent_hooks("claude", home.path());

    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    let cmd = after["statusLine"]["command"].as_str().unwrap_or_default();
    assert!(cmd.ends_with(" statusline"), "status line set: {after}");
}

// ── #719: wrapper scripts must honor the override and survive healing ──

#[test]
fn claude_wrapper_scripts_emit_override_verbatim_and_quoted() {
    let _iso = lean_ctx::core::data_dir::isolated_data_dir();
    // A portable form WITH a space — quoting is part of the contract.
    lean_ctx::test_env::set_var(
        "LEAN_CTX_HOOK_BINARY",
        "$HOME/App Data/npm/node_modules/lean-ctx-bin/bin/lean-ctx.exe",
    );
    let home = tempfile::tempdir().unwrap();

    install_claude_hook_scripts(home.path());

    let hooks_dir = home.path().join(".claude/hooks");
    for (file, needle) in [
        (
            "lean-ctx-rewrite-native",
            "exec \"$HOME/App Data/npm/node_modules/lean-ctx-bin/bin/lean-ctx.exe\" hook rewrite",
        ),
        (
            "lean-ctx-redirect-native",
            "exec \"$HOME/App Data/npm/node_modules/lean-ctx-bin/bin/lean-ctx.exe\" hook redirect",
        ),
        (
            "lean-ctx-rewrite.sh",
            "LEAN_CTX_BIN=\"$HOME/App Data/npm/node_modules/lean-ctx-bin/bin/lean-ctx.exe\"",
        ),
    ] {
        let content = std::fs::read_to_string(hooks_dir.join(file)).expect(file);
        assert!(
            content.contains(needle),
            "{file} must carry the quoted portable form, got:\n{content}"
        );
        assert!(
            !content.contains(&resolve_binary_path()),
            "{file}: no machine-absolute path may leak into a synced wrapper"
        );
    }

    lean_ctx::test_env::remove_var("LEAN_CTX_HOOK_BINARY");
}

#[test]
fn heal_without_override_preserves_working_portable_wrapper() {
    let _iso = lean_ctx::core::data_dir::isolated_data_dir();
    lean_ctx::test_env::remove_var("LEAN_CTX_HOOK_BINARY");
    let home = tempfile::tempdir().unwrap();

    // The synced peer's portable wrapper resolves on THIS machine: the
    // binary it points at exists under this home.
    let bin_dir = home.path().join(".local/bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::write(bin_dir.join("lean-ctx"), "#!/bin/sh\nexit 0\n").unwrap();

    let hooks_dir = home.path().join(".claude/hooks");
    std::fs::create_dir_all(&hooks_dir).unwrap();
    let portable = "#!/bin/sh\nexec \"$HOME/.local/bin/lean-ctx\" hook rewrite\n";
    let wrapper = hooks_dir.join("lean-ctx-rewrite-native");
    std::fs::write(&wrapper, portable).unwrap();

    // Session heal on the machine WITHOUT the override (the #719 scenario):
    // the working portable wrapper must survive byte-for-byte.
    install_claude_hook_scripts(home.path());
    assert_eq!(
        std::fs::read_to_string(&wrapper).unwrap(),
        portable,
        "heal must not stamp a machine-absolute path over a working portable wrapper"
    );

    // A portable wrapper whose binary does NOT resolve here is genuinely
    // broken — healing must replace it.
    let broken = "#!/bin/sh\nexec \"$HOME/nonexistent/lean-ctx\" hook redirect\n";
    let redirect = hooks_dir.join("lean-ctx-redirect-native");
    std::fs::write(&redirect, broken).unwrap();
    install_claude_hook_scripts(home.path());
    let healed = std::fs::read_to_string(&redirect).unwrap();
    assert_ne!(healed, broken, "a dead portable wrapper must be healed");
    assert!(healed.contains(" hook redirect"));
}

#[test]
fn wrapper_binary_token_parses_all_generated_forms() {
    // Quoted native wrapper.
    assert_eq!(
        wrapper_binary_token("#!/bin/sh\nexec \"$HOME/b in/lean-ctx\" hook rewrite\n").as_deref(),
        Some("$HOME/b in/lean-ctx")
    );
    // Legacy unquoted native wrapper (pre-#719 installs).
    assert_eq!(
        wrapper_binary_token("#!/bin/sh\nexec /c/Users/B/lean-ctx.exe hook redirect\n").as_deref(),
        Some("/c/Users/B/lean-ctx.exe")
    );
    // Rewrite script assignment, quoted and legacy-unquoted.
    assert_eq!(
        wrapper_binary_token("set -euo pipefail\nLEAN_CTX_BIN=\"$HOME/x/lean-ctx\"\n").as_deref(),
        Some("$HOME/x/lean-ctx")
    );
    assert_eq!(wrapper_binary_token("#!/bin/sh\nexit 0\n"), None);
}

#[test]
fn hooks_installed_for_is_false_without_artifacts() {
    let tmp = unique_tmp_dir("leanctx_refresh_empty");
    for agent in REFRESHABLE_HOOK_AGENTS {
        // `codex` resolves its dir via the global CODEX_HOME-aware resolver
        // (not the passed home), so it cannot be isolated to a temp dir here;
        // its detection is exercised by the marker-content test instead.
        if *agent == "codex" {
            continue;
        }
        assert!(
            !hooks_installed_for(agent, &tmp),
            "`{agent}` should not be detected as installed in an empty home"
        );
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn hooks_installed_for_detects_marker_content() {
    let tmp = unique_tmp_dir("leanctx_refresh_marker");
    let hooks = tmp.join(".codeium/windsurf/hooks.json");
    std::fs::create_dir_all(hooks.parent().unwrap()).unwrap();

    // A foreign hooks.json must not trigger a refresh.
    std::fs::write(&hooks, "{\"hooks\":{}}").unwrap();
    assert!(!hooks_installed_for("windsurf", &tmp));

    // Once it mentions lean-ctx, it is ours and must be refreshed.
    std::fs::write(&hooks, "{\"hooks\":{\"cmd\":\"lean-ctx hook rewrite\"}}").unwrap();
    assert!(hooks_installed_for("windsurf", &tmp));

    let _ = std::fs::remove_dir_all(&tmp);
}

fn unique_tmp_dir(prefix: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("{prefix}_{}_{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn bash_path_unix_unchanged() {
    assert_eq!(
        to_bash_compatible_path("/usr/local/bin/lean-ctx"),
        "/usr/local/bin/lean-ctx"
    );
}

#[test]
fn bash_path_home_unchanged() {
    assert_eq!(
        to_bash_compatible_path("/home/user/.cargo/bin/lean-ctx"),
        "/home/user/.cargo/bin/lean-ctx"
    );
}

#[test]
fn bash_path_windows_drive_converted() {
    assert_eq!(
        to_bash_compatible_path("C:\\Users\\Fraser\\bin\\lean-ctx.exe"),
        "/c/Users/Fraser/bin/lean-ctx.exe"
    );
}

#[test]
fn bash_path_windows_lowercase_drive() {
    assert_eq!(
        to_bash_compatible_path("D:\\tools\\lean-ctx.exe"),
        "/d/tools/lean-ctx.exe"
    );
}

#[test]
fn bash_path_windows_forward_slashes() {
    assert_eq!(
        to_bash_compatible_path("C:/Users/Fraser/bin/lean-ctx.exe"),
        "/c/Users/Fraser/bin/lean-ctx.exe"
    );
}

#[test]
fn bash_path_bare_name_unchanged() {
    assert_eq!(to_bash_compatible_path("lean-ctx"), "lean-ctx");
}

// MSYS2 drive mapping applies on Windows hosts only — on Linux/macOS
// /c/… is a literal directory and must pass through (GH #397).
#[cfg(windows)]
#[test]
fn normalize_msys2_path() {
    assert_eq!(
        normalize_tool_path("/c/Users/game/Downloads/project"),
        "C:/Users/game/Downloads/project"
    );
    assert_eq!(
        normalize_tool_path("/d/Projects/app/src"),
        "D:/Projects/app/src"
    );
}

#[cfg(not(windows))]
#[test]
fn normalize_msys2_path_untouched_on_unix() {
    assert_eq!(
        lean_ctx::core::pathutil::normalize_tool_path_lexical("/c/Users/game/Downloads/project"),
        "/c/Users/game/Downloads/project"
    );
}

#[test]
fn normalize_backslashes() {
    assert_eq!(
        normalize_tool_path("C:\\Users\\game\\project\\src"),
        "C:/Users/game/project/src"
    );
}

#[test]
fn normalize_mixed_separators() {
    assert_eq!(
        normalize_tool_path("C:\\Users/game\\project/src"),
        "C:/Users/game/project/src"
    );
}

#[test]
fn normalize_double_slashes() {
    assert_eq!(
        normalize_tool_path("/home/user//project///src"),
        "/home/user/project/src"
    );
}

#[test]
fn normalize_trailing_slash() {
    assert_eq!(
        normalize_tool_path("/home/user/project/"),
        "/home/user/project"
    );
}

#[test]
fn normalize_root_preserved() {
    assert_eq!(normalize_tool_path("/"), "/");
}

#[test]
fn normalize_windows_root_preserved() {
    assert_eq!(normalize_tool_path("C:/"), "C:/");
}

#[test]
fn normalize_unix_path_unchanged() {
    assert_eq!(
        normalize_tool_path("/home/user/project/src/main.rs"),
        "/home/user/project/src/main.rs"
    );
}

#[test]
fn normalize_relative_path_unchanged() {
    assert_eq!(normalize_tool_path("src/main.rs"), "src/main.rs");
}

#[test]
fn normalize_dot_unchanged() {
    assert_eq!(normalize_tool_path("."), ".");
}

#[test]
fn normalize_unc_path_preserved() {
    assert_eq!(
        normalize_tool_path("//server/share/file"),
        "//server/share/file"
    );
}

#[test]
fn cursor_hook_config_has_version_and_object_hooks() {
    let config = serde_json::json!({
        "version": 1,
        "hooks": {
            "preToolUse": [
                {
                    "matcher": "terminal_command",
                    "command": "lean-ctx hook rewrite"
                },
                {
                    "matcher": "read_file|grep|search|list_files|list_directory",
                    "command": "lean-ctx hook redirect"
                }
            ]
        }
    });

    let json_str = serde_json::to_string_pretty(&config).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();

    assert_eq!(parsed["version"], 1);
    assert!(parsed["hooks"].is_object());
    assert!(parsed["hooks"]["preToolUse"].is_array());
    assert_eq!(parsed["hooks"]["preToolUse"].as_array().unwrap().len(), 2);
    assert_eq!(
        parsed["hooks"]["preToolUse"][0]["matcher"],
        "terminal_command"
    );
}

#[test]
fn cursor_hook_detects_old_format_needs_migration() {
    let old_format = r#"{"hooks":[{"event":"preToolUse","command":"lean-ctx hook rewrite"}]}"#;
    let has_correct = old_format.contains("\"version\"") && old_format.contains("\"preToolUse\"");
    assert!(
        !has_correct,
        "Old format should be detected as needing migration"
    );
}

#[test]
fn gemini_hook_config_has_type_command() {
    let binary = "lean-ctx";
    let rewrite_cmd = format!("{binary} hook rewrite");
    let redirect_cmd = format!("{binary} hook redirect");

    let hook_config = serde_json::json!({
        "hooks": {
            "BeforeTool": [
                {
                    "hooks": [{
                        "type": "command",
                        "command": rewrite_cmd
                    }]
                },
                {
                    "hooks": [{
                        "type": "command",
                        "command": redirect_cmd
                    }]
                }
            ]
        }
    });

    let parsed = hook_config;
    let before_tool = parsed["hooks"]["BeforeTool"].as_array().unwrap();
    assert_eq!(before_tool.len(), 2);

    let first_hook = &before_tool[0]["hooks"][0];
    assert_eq!(first_hook["type"], "command");
    assert_eq!(first_hook["command"], "lean-ctx hook rewrite");

    let second_hook = &before_tool[1]["hooks"][0];
    assert_eq!(second_hook["type"], "command");
    assert_eq!(second_hook["command"], "lean-ctx hook redirect");
}

#[test]
fn gemini_hook_old_format_detected() {
    let old_format = r#"{"hooks":{"BeforeTool":[{"command":"lean-ctx hook rewrite"}]}}"#;
    let has_new = old_format.contains("hook rewrite")
        && old_format.contains("hook redirect")
        && old_format.contains("\"type\"");
    assert!(!has_new, "Missing 'type' field should trigger migration");
}

#[test]
fn rewrite_script_uses_registry_pattern() {
    let script = generate_rewrite_script("/usr/bin/lean-ctx");
    assert!(script.contains(r"git\ *"), "script missing git pattern");
    assert!(script.contains(r"cargo\ *"), "script missing cargo pattern");
    assert!(script.contains(r"npm\ *"), "script missing npm pattern");
    assert!(script.contains(r"rg\ *"), "script missing rg pattern");
    assert!(script.contains(r"ls\ *"), "script missing ls pattern");
    assert!(
        script.contains("LEAN_CTX_BIN=\"/usr/bin/lean-ctx\""),
        "script missing binary path"
    );
    assert!(
        script.contains("PowerShell|powershell"),
        "rewrite script must accept PowerShell tool names for Windows compatibility"
    );
}

#[test]
fn compact_rewrite_script_uses_registry_pattern() {
    let script = generate_compact_rewrite_script("/usr/bin/lean-ctx");
    assert!(script.contains(r"git\ *"), "compact script missing git");
    assert!(script.contains(r"cargo\ *"), "compact script missing cargo");
    assert!(script.contains(r"rg\ *"), "compact script missing rg");
}

#[test]
fn rewrite_scripts_contain_all_registry_commands() {
    let script = generate_rewrite_script("lean-ctx");
    let compact = generate_compact_rewrite_script("lean-ctx");
    for entry in lean_ctx_ext::rewrite_registry::REWRITE_COMMANDS {
        if matches!(
            entry.category,
            lean_ctx_ext::rewrite_registry::Category::FileRead
        ) {
            continue;
        }
        let pattern = if entry.command.contains('-') {
            format!("{}*", entry.command.replace('-', r"\-"))
        } else {
            format!(r"{}\ *", entry.command)
        };
        assert!(
            script.contains(&pattern),
            "rewrite_script missing '{}' (pattern: {})",
            entry.command,
            pattern
        );
        assert!(
            compact.contains(&pattern),
            "compact_rewrite_script missing '{}' (pattern: {})",
            entry.command,
            pattern
        );
    }
}

#[test]
fn rewrite_script_skips_multiline_commands() {
    let script = generate_rewrite_script("lean-ctx");
    assert!(
        script.contains(r"grep -qF '\n'"),
        "rewrite script must guard against unresolved JSON \\n (#787)"
    );
    let compact = generate_compact_rewrite_script("lean-ctx");
    assert!(
        compact.contains(r"grep -qF '\n'"),
        "compact rewrite script must guard against unresolved JSON \\n (#787)"
    );
}

/// Denying native tools made agents fail and retry instead of working, so
/// even agents that *can* run Replace default to Hybrid.
#[test]
fn replace_capable_agents_default_to_hybrid() {
    let _env = lean_ctx::core::data_dir::test_env_lock();
    for agent in REPLACE_AGENTS {
        assert_eq!(recommend_hook_mode(agent), HookMode::Hybrid, "{agent}");
    }
    assert!(!replace_mode_chosen());
}

#[test]
fn explicit_replace_is_honoured_and_arms_the_deny_hook() {
    let _env = lean_ctx::core::data_dir::test_env_lock();
    lean_ctx::test_env::set_var("LEAN_CTX_HOOK_MODE", "replace");
    assert_eq!(recommend_hook_mode("claude"), HookMode::Replace);
    assert_eq!(recommend_hook_mode("codex"), HookMode::Replace);
    assert!(replace_mode_chosen());
    lean_ctx::test_env::set_var("LEAN_CTX_HOOK_MODE", "auto");
    assert_eq!(recommend_hook_mode("claude"), HookMode::Hybrid);
    assert!(!replace_mode_chosen());
    lean_ctx::test_env::remove_var("LEAN_CTX_HOOK_MODE");
}

#[test]
fn hybrid_fallback_agents() {
    let _env = lean_ctx::core::data_dir::test_env_lock();
    assert_eq!(recommend_hook_mode("crush"), HookMode::Hybrid);
    assert_eq!(recommend_hook_mode("cline"), HookMode::Hybrid);
    assert_eq!(recommend_hook_mode("kiro"), HookMode::Hybrid);
}

#[test]
fn unknown_agent_falls_back_to_mcp() {
    let _env = lean_ctx::core::data_dir::test_env_lock();
    assert_eq!(recommend_hook_mode("unknown-agent"), HookMode::Mcp);
}

// Drive translation only applies on Windows hosts (GH #397).
#[cfg(windows)]
#[test]
fn from_bash_to_native_converts_msys_drive() {
    assert_eq!(
        from_bash_to_native_path("/c/Users/ABC/lean-ctx"),
        "C:/Users/ABC/lean-ctx"
    );
    assert_eq!(
        from_bash_to_native_path("/d/Program Files/lean-ctx.exe"),
        "D:/Program Files/lean-ctx.exe"
    );
}

#[test]
fn from_bash_to_native_unix_path_unchanged() {
    assert_eq!(
        from_bash_to_native_path("/usr/local/bin/lean-ctx"),
        "/usr/local/bin/lean-ctx"
    );
}

#[test]
fn from_bash_to_native_bare_name() {
    assert_eq!(from_bash_to_native_path("lean-ctx"), "lean-ctx");
}

#[test]
fn windows_path_to_bash_form() {
    let native = r"C:\Users\ABC\AppData\Local\lean-ctx\lean-ctx.exe";
    let bash = to_bash_compatible_path(native);
    assert_eq!(bash, "/c/Users/ABC/AppData/Local/lean-ctx/lean-ctx.exe");
}

// The bash→native return leg only translates on Windows hosts (GH #397).
#[cfg(windows)]
#[test]
fn roundtrip_windows_path() {
    let native = r"C:\Users\ABC\AppData\Local\lean-ctx\lean-ctx.exe";
    let bash = to_bash_compatible_path(native);
    let back = from_bash_to_native_path(&bash);
    assert_eq!(back, "C:/Users/ABC/AppData/Local/lean-ctx/lean-ctx.exe");
}

#[test]
fn roundtrip_unix_path() {
    let native = "/usr/local/bin/lean-ctx";
    let bash = to_bash_compatible_path(native);
    assert_eq!(bash, native);
    let back = from_bash_to_native_path(&bash);
    assert_eq!(back, native);
}

#[test]
fn disabled_env_caps_replace_at_hybrid() {
    let _env = lean_ctx::core::data_dir::test_env_lock();
    lean_ctx::test_env::set_var("LEAN_CTX_HOOK_MODE", "replace");
    lean_ctx::test_env::set_var("LEAN_CTX_DISABLED", "1");
    assert_eq!(recommend_hook_mode("claude"), HookMode::Hybrid);
    assert_eq!(recommend_hook_mode("cursor"), HookMode::Hybrid);
    assert_eq!(recommend_hook_mode("crush"), HookMode::Hybrid);
    assert!(!replace_mode_chosen());
    lean_ctx::test_env::remove_var("LEAN_CTX_DISABLED");
    lean_ctx::test_env::remove_var("LEAN_CTX_HOOK_MODE");
    assert_eq!(recommend_hook_mode("unknown-agent"), HookMode::Mcp);
}

#[test]
fn shadow_mode_false_env_caps_replace_at_hybrid() {
    let _env = lean_ctx::core::data_dir::test_env_lock();
    lean_ctx::test_env::set_var("LEAN_CTX_HOOK_MODE", "replace");
    lean_ctx::test_env::set_var("LEAN_CTX_SHADOW_MODE", "false");
    assert_eq!(recommend_hook_mode("claude"), HookMode::Hybrid);
    assert_eq!(recommend_hook_mode("gemini"), HookMode::Hybrid);
    assert!(!replace_mode_chosen());
    lean_ctx::test_env::remove_var("LEAN_CTX_SHADOW_MODE");
    lean_ctx::test_env::remove_var("LEAN_CTX_HOOK_MODE");
}

#[test]
fn heal_off_env_caps_replace_at_hybrid() {
    let _env = lean_ctx::core::data_dir::test_env_lock();
    lean_ctx::test_env::set_var("LEAN_CTX_HOOK_MODE", "replace");
    lean_ctx::test_env::set_var("LEAN_CTX_HEAL", "off");
    assert_eq!(recommend_hook_mode("claude"), HookMode::Hybrid);
    lean_ctx::test_env::remove_var("LEAN_CTX_HEAL");
    lean_ctx::test_env::remove_var("LEAN_CTX_HOOK_MODE");
}

#[test]
fn mcp_only_agents_are_supported_but_claim_no_hook_surface() {
    // #1402: CodeWhale must be reported as a first-class `init --agent` target
    // (so `wrap` points at the working command instead of "unsupported"),
    // while staying out of the two lists that promise shell hooks.
    assert!(MCP_ONLY_AGENTS.contains(&"codewhale"));
    // #2198: Muse Code is MCP-only too.
    assert!(MCP_ONLY_AGENTS.contains(&"muse"));
    for agent in MCP_ONLY_AGENTS {
        assert!(is_supported_agent(agent), "`{agent}` must be supported");
        assert!(
            !HYBRID_AGENTS.contains(agent),
            "`{agent}` must not promise shell hooks it does not have"
        );
        assert!(
            !REPLACE_AGENTS.contains(agent),
            "`{agent}` has no deny infrastructure"
        );
    }
}

#[test]
fn runtime_only_setup_dispatch_avoids_rule_writers() {
    let _env_lock = lean_ctx::core::data_dir::test_env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let config_dir = home.join("lean-ctx-config");

    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::create_dir_all(home.join(".cursor")).unwrap();
    std::fs::create_dir_all(home.join(".config/crush")).unwrap();
    std::fs::create_dir_all(home.join(".hermes")).unwrap();
    std::fs::create_dir_all(home.join(".kiro")).unwrap();
    std::fs::create_dir_all(home.join(".config/opencode")).unwrap();

    let _home_guard = lean_ctx::test_env::EnvVarGuard::set("HOME", home.to_string_lossy().as_ref());
    let _profile_guard =
        lean_ctx::test_env::EnvVarGuard::set("USERPROFILE", home.to_string_lossy().as_ref());
    let _config_guard = lean_ctx::test_env::EnvVarGuard::set(
        "LEAN_CTX_CONFIG_DIR",
        config_dir.to_string_lossy().as_ref(),
    );
    let _rules_guard = lean_ctx::test_env::EnvVarGuard::set("LEAN_CTX_RULES_INJECTION", "shared");
    let _scope_guard = lean_ctx::test_env::EnvVarGuard::set("LEAN_CTX_RULES_SCOPE", "global");

    install_agent_runtime_hook_with_mode("claude", true, HookMode::Hybrid);
    install_agent_runtime_hook_with_mode("cursor", true, HookMode::Hybrid);

    // These agents have no independent runtime hook surface. Their MCP config
    // is handled by setup separately; runtime-only dispatch must not invoke the
    // full rule-writing installer.
    install_agent_runtime_hook_with_mode("crush", true, HookMode::Hybrid);
    install_agent_runtime_hook_with_mode("hermes", true, HookMode::Hybrid);
    install_agent_runtime_hook_with_mode("kiro", true, HookMode::Hybrid);
    install_agent_runtime_hook_with_mode("opencode", true, HookMode::Hybrid);

    let claude_dir = lean_ctx::core::editor_registry::claude_state_dir(home);

    assert!(
        claude_dir.join("hooks/lean-ctx-rewrite.sh").exists(),
        "runtime-only Claude setup must retain functional hooks"
    );

    assert!(
        home.join(".cursor/hooks/lean-ctx-rewrite.sh").exists(),
        "runtime-only Cursor setup must retain functional hooks"
    );

    assert!(
        !claude_dir.join("CLAUDE.md").exists(),
        "runtime-only setup must not create Claude steering"
    );

    assert!(
        !home.join(".cursor/rules/lean-ctx.mdc").exists(),
        "runtime-only setup must not create Cursor rules"
    );

    assert!(
        !home.join(".config/crush/rules/lean-ctx.md").exists(),
        "runtime-only setup must not create Crush rules"
    );

    assert!(
        !home.join(".hermes/HERMES.md").exists(),
        "runtime-only setup must not create Hermes rules"
    );

    assert!(
        !home.join(".kiro/steering/lean-ctx.md").exists(),
        "runtime-only setup must not create Kiro steering"
    );

    assert!(
        !home.join(".config/opencode/AGENTS.md").exists(),
        "runtime-only setup must not create OpenCode rules"
    );
}

const SPACED_EXE: &str = "C:/Users/u/AppData/Local/Author Software/nvm/installs/v24.22.2/node_modules/lean-ctx-bin/bin/lean-ctx.exe";

#[test]
fn hook_binary_token_quotes_only_when_needed() {
    assert_eq!(
        hook_binary_token("/usr/local/bin/lean-ctx"),
        "/usr/local/bin/lean-ctx"
    );
    assert_eq!(hook_binary_token("lean-ctx"), "lean-ctx");
    assert_eq!(hook_binary_token(SPACED_EXE), format!("\"{SPACED_EXE}\""));
    assert_eq!(
        hook_binary_token("/Users/First Last/bin/lean-ctx"),
        "\"/Users/First Last/bin/lean-ctx\""
    );
    assert_eq!(
        hook_binary_token("/opt/a(b)/lean-ctx"),
        "\"/opt/a(b)/lean-ctx\""
    );
    // Already quoted stays as is; the `$HOME` portable form is not quoted.
    assert_eq!(hook_binary_token("\"/a b/lean-ctx\""), "\"/a b/lean-ctx\"");
    assert_eq!(
        hook_binary_token("$HOME/.local/bin/lean-ctx"),
        "$HOME/.local/bin/lean-ctx"
    );
}

#[test]
fn hook_shell_command_quotes_spaced_binary() {
    assert_eq!(
        hook_shell_command("/usr/bin/lean-ctx", "observe"),
        "/usr/bin/lean-ctx hook observe"
    );
    assert_eq!(
        hook_shell_command(SPACED_EXE, "observe"),
        format!("\"{SPACED_EXE}\" hook observe")
    );
}

#[test]
fn claude_hook_uses_exec_form_only_on_windows_for_quoted_paths() {
    let cmd = hook_shell_command(SPACED_EXE, "observe");
    assert_eq!(
        claude_command_hook_for(&cmd, true),
        serde_json::json!({"type": "command", "command": SPACED_EXE, "args": ["hook", "observe"]})
    );
    assert_eq!(
        claude_command_hook_for(&cmd, false),
        serde_json::json!({"type": "command", "command": cmd})
    );
    // Plain and portable commands keep the shell form on Windows too.
    let plain = "C:/bin/lean-ctx.exe hook observe";
    assert_eq!(
        claude_command_hook_for(plain, true),
        serde_json::json!({"type": "command", "command": plain})
    );
    let portable = "\"%USERPROFILE%\\a b\\lean-ctx.exe\" hook observe";
    assert_eq!(
        claude_command_hook_for(portable, true),
        serde_json::json!({"type": "command", "command": portable})
    );
}

#[test]
fn split_quoted_program_unescapes() {
    assert_eq!(
        split_quoted_program("\"/a b/lean-ctx\" hook rewrite"),
        Some(("/a b/lean-ctx".to_string(), " hook rewrite"))
    );
    assert_eq!(
        split_quoted_program("\"/a\\\"b/lean-ctx\" hook x"),
        Some(("/a\"b/lean-ctx".to_string(), " hook x"))
    );
    assert_eq!(split_quoted_program("/plain/lean-ctx hook x"), None);
    assert_eq!(split_quoted_program("\"/unterminated hook x"), None);
}

#[test]
fn split_hook_command_detection() {
    assert!(is_split_hook_command(&format!("{SPACED_EXE} hook observe")));
    assert!(is_split_hook_command(
        "/Users/First Last/bin/lean-ctx hook rewrite"
    ));
    assert!(!is_split_hook_command(&format!(
        "\"{SPACED_EXE}\" hook observe"
    )));
    assert!(!is_split_hook_command("/usr/bin/lean-ctx hook observe"));
    // A user wrapper that mentions lean-ctx is not ours.
    assert!(!is_split_hook_command("redact-wrap lean-ctx hook rewrite"));
    assert!(!is_split_hook_command("/a b/other-tool hook observe"));

    let content = serde_json::json!({"hooks": {"Stop": [{"hooks": [
        {"type": "command", "command": format!("{SPACED_EXE} hook observe")}
    ]}]}})
    .to_string();
    assert!(content_has_split_hook_command(&content));
    let healthy =
        serde_json::json!({"hooks": [{"command": "/usr/bin/lean-ctx hook observe"}]}).to_string();
    assert!(!content_has_split_hook_command(&healthy));
}

#[test]
fn hook_command_line_reads_exec_form() {
    let exec =
        serde_json::json!({"type": "command", "command": SPACED_EXE, "args": ["hook", "observe"]});
    assert_eq!(
        hook_command_line(&exec).as_deref(),
        Some(format!("\"{SPACED_EXE}\" hook observe").as_str())
    );
    let shell = serde_json::json!({"type": "command", "command": "lean-ctx hook observe"});
    assert_eq!(
        hook_command_line(&shell).as_deref(),
        Some("lean-ctx hook observe")
    );
    assert_eq!(
        hook_command_line(&serde_json::json!({"type": "command"})),
        None
    );
}

/// `install_agent_hook_with_mode` for the MCP-only agents, the hook installer
/// without project files for the others.
fn install_for_test(agent: &str) {
    if matches!(agent, "crush" | "grok" | "opencode" | "qwen") {
        install_agent_hook_with_mode(agent, true, HookMode::Hybrid);
    } else {
        install_agent_runtime_hook_with_mode(agent, true, HookMode::Hybrid);
    }
}

fn put_file(path: &std::path::Path, content: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

/// A config lean-ctx cannot read or parse was replaced by one that holds only
/// the lean-ctx entry. It must stay byte-identical for every agent.
#[test]
fn invalid_agent_config_stays_byte_identical() {
    use super::agents::governor_hosts::test_support::{TestEnv, read_json};

    let broken_json: [&[u8]; 3] = [
        b"{\"mine\": {\"key\": 1}, \"hooks\": {\n",
        b"{\"mine\": \"\xff\xfe\"}\n",
        b"[\"mine\"]\n",
    ];
    let broken_toml: [&[u8]; 2] = [b"mine = \n[[hooks\n", b"mine = \"\xff\xfe\"\n"];

    for (agent, file) in [
        ("claude", ".claude/settings.json"),
        ("codebuddy", ".codebuddy/settings.json"),
        ("cursor", ".cursor/hooks.json"),
        ("gemini", ".gemini/settings.json"),
        ("antigravity", ".gemini/settings.json"),
        ("antigravity", ".gemini/antigravity/mcp_config.json"),
        ("antigravity-cli", ".gemini/antigravity-cli/mcp_config.json"),
        ("antigravity-cli", ".gemini/config/import_manifest.json"),
        ("codex", ".codex/hooks.json"),
        ("codex", ".codex/config.toml"),
        ("windsurf", ".codeium/windsurf/hooks.json"),
        ("copilot", ".copilot/hooks/hooks.json"),
        ("qoder", ".qoder/settings.json"),
        ("jetbrains", ".jb-mcp.json"),
        ("crush", ".config/crush/crush.json"),
        ("opencode", ".config/opencode/opencode.json"),
        ("qwen", ".qwen/settings.json"),
        ("vibe", ".vibe/hooks.toml"),
        ("grok", ".grok/config.toml"),
    ] {
        let env = TestEnv::new();
        lean_ctx::test_env::remove_var("GROK_HOME");
        let path = env.path().join(file);
        let is_toml = path.extension().is_some_and(|ext| ext == "toml");
        let cases: &[&[u8]] = if is_toml { &broken_toml } else { &broken_json };
        for case in cases {
            put_file(&path, case);
            install_for_test(agent);
            assert_eq!(
                std::fs::read(&path).unwrap(),
                *case,
                "{agent} changed {file} holding {:?}",
                String::from_utf8_lossy(case)
            );
        }
        if is_toml {
            continue;
        }
        // Valid JSON, but the values lean-ctx merges into are not objects.
        put_file(
            &path,
            br#"{"hooks": "mine", "mcpServers": "mine", "mcp": "mine", "imports": "mine"}"#,
        );
        install_for_test(agent);
        let config = read_json(&path);
        for key in ["hooks", "mcpServers", "mcp", "imports"] {
            assert_eq!(config[key], "mine", "{agent} replaced `{key}` in {file}");
        }
    }
}

/// The user's hooks (also one on the matcher lean-ctx uses, and one on an event
/// it uses) and other keys survive; a stale lean-ctx entry does not, and a
/// second run writes nothing.
#[test]
fn user_hooks_survive_and_second_install_changes_nothing() {
    use super::agents::governor_hosts::test_support::TestEnv;

    type Entry<'a> = &'a dyn Fn(&str, &str) -> serde_json::Value;
    const USER: &str = "/usr/local/bin/my-guard --strict";
    let grouped = |matcher: &str, command: &str| {
        serde_json::json!({
            "matcher": matcher,
            "hooks": [{ "type": "command", "command": command }]
        })
    };
    let with_matcher = |matcher: &str, command: &str| serde_json::json!({ "matcher": matcher, "command": command });
    let command_only = |_: &str, command: &str| serde_json::json!({ "command": command });
    let bash = |_: &str, command: &str| serde_json::json!({ "type": "command", "bash": command });

    let gemini_shell = "shell|execute_command|run_shell_command";
    let antigravity_shell = "shell|execute_command|run_shell_command|run_command";
    #[rustfmt::skip]
    let table: [(&str, &str, &str, &str, &str, &str, Entry<'_>); 9] = [
        ("claude", ".claude/settings.json", "PreToolUse", "PostToolUse", "Bash", "rewrite", &grouped),
        ("codebuddy", ".codebuddy/settings.json", "PreToolUse", "PostToolUse", "Bash|bash", "rewrite", &grouped),
        ("qoder", ".qoder/settings.json", "PreToolUse", "PostToolUse", "Bash", "rewrite", &grouped),
        ("codex", ".codex/hooks.json", "PreToolUse", "PostToolUse", "Bash|Read|Grep|Glob", "codex-pretooluse", &grouped),
        ("gemini", ".gemini/settings.json", "BeforeTool", "AfterTool", gemini_shell, "rewrite", &grouped),
        ("antigravity", ".gemini/settings.json", "BeforeTool", "AfterTool", antigravity_shell, "rewrite", &grouped),
        ("cursor", ".cursor/hooks.json", "preToolUse", "postToolUse", "Shell", "rewrite", &with_matcher),
        ("copilot", ".copilot/hooks/hooks.json", "preToolUse", "postToolUse", "", "rewrite", &bash),
        // Windsurf keeps an entry with another binary path, so none is seeded.
        ("windsurf", ".codeium/windsurf/hooks.json", "pre_mcp_tool_use", "post_mcp_tool_use", "", "", &command_only),
    ];

    for (agent, file, before_tool, after_tool, matcher, stale_action, entry) in table {
        let env = TestEnv::new();
        let path = env.path().join(file);
        let mut first = vec![entry(matcher, USER)];
        if !stale_action.is_empty() {
            let stale = format!("/old/bin/lean-ctx hook {stale_action}");
            first.push(entry(matcher, &stale));
        }
        let seed = serde_json::json!({
            "mine": { "keep": [1, 2] },
            "hooks": {
                before_tool: first,
                after_tool: [entry(".*", USER)],
                "MyOwnEvent": [entry("*", USER)]
            }
        });
        put_file(&path, seed.to_string().as_bytes());

        install_for_test(agent);
        let installed = std::fs::read_to_string(&path).unwrap();
        let config: serde_json::Value = serde_json::from_str(&installed).unwrap();
        assert_eq!(config["mine"], seed["mine"], "{agent}: {installed}");
        for event in [before_tool, after_tool, "MyOwnEvent"] {
            let count = config["hooks"][event].to_string().matches(USER).count();
            assert_eq!(count, 1, "{agent} {event}: {installed}");
        }
        assert!(!installed.contains("/old/bin/"), "{agent}: {installed}");
        assert!(
            config["hooks"][before_tool]
                .to_string()
                .contains("lean-ctx"),
            "{agent}: {installed}"
        );

        install_for_test(agent);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            installed,
            "{agent}: the second run changed {file}"
        );
    }
}

/// Antigravity overwrote any file that held `"mcpServers": {}`; the other keys
/// and servers survive for every named-server writer.
#[test]
fn user_mcp_config_survives_and_second_install_changes_nothing() {
    use super::agents::governor_hosts::test_support::{TestEnv, read_json};

    for (agent, file, root_key) in [
        (
            "antigravity",
            ".gemini/antigravity/mcp_config.json",
            "mcpServers",
        ),
        (
            "antigravity-cli",
            ".gemini/antigravity-cli/mcp_config.json",
            "mcpServers",
        ),
        ("jetbrains", ".jb-mcp.json", "mcpServers"),
        ("crush", ".config/crush/crush.json", "mcp"),
        ("qwen", ".qwen/settings.json", "mcpServers"),
    ] {
        for servers in [
            serde_json::json!({}),
            // A path that names lean-ctx is not its entry.
            serde_json::json!({ "other": { "command": "/src/lean-ctx/other-server" } }),
        ] {
            let env = TestEnv::new();
            let path = env.path().join(file);
            let seed = serde_json::json!({ "mine": { "keep": true }, root_key: servers });
            // Pretty, so an empty list reads exactly `"mcpServers": {}`.
            put_file(
                &path,
                serde_json::to_string_pretty(&seed).unwrap().as_bytes(),
            );

            install_for_test(agent);
            let installed = std::fs::read(&path).unwrap();
            let mut config = read_json(&path);
            let lean_ctx = config[root_key].as_object_mut().unwrap().remove("lean-ctx");
            assert!(lean_ctx.is_some(), "{agent}: lean-ctx not registered");
            assert_eq!(config, seed, "{agent} changed the user's part of {file}");

            install_for_test(agent);
            assert_eq!(std::fs::read(&path).unwrap(), installed, "{agent}");
        }
    }
}

/// Side-by-side builds (`lean-ctx-test`) used to register themselves beside the
/// installed binary on every start. A refresh leaves one registration, the
/// installed one, and keeps every foreign hook and wrapper script.
#[cfg(unix)]
#[test]
fn refresh_collapses_registrations_of_renamed_builds() {
    let _iso = lean_ctx::core::data_dir::isolated_data_dir();
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let program = |name: &str, content: &[u8]| {
        let path = home.join("bin").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        path.to_string_lossy().into_owned()
    };
    let installed = program("lean-ctx", b"\x7fELF");
    let renamed = [
        program("lean-ctx-test", b"\x7fELF"),
        program("lean-ctx-neu", b"\xcf\xfa\xed\xfe"),
    ];
    let wrapper = program("lean-ctx-wrapper", b"#!/bin/sh\n");

    let saved: Vec<_> = ["HOME", "CODEX_HOME"]
        .map(|k| (k, std::env::var(k).ok()))
        .into();
    lean_ctx::test_env::set_var("HOME", home);
    lean_ctx::test_env::set_var("CODEX_HOME", home.join(".codex"));

    let configs = [
        ("claude", home.join(".claude/settings.json")),
        ("cursor", home.join(".cursor/hooks.json")),
        ("codex", home.join(".codex/hooks.json")),
    ];
    let mut results = Vec::new();
    for (agent, path) in &configs {
        let install = |binary: &str| {
            lean_ctx::test_env::set_var("LEAN_CTX_HOOK_BINARY", binary);
            refresh_agent_hooks(agent, home);
            lean_ctx::test_env::remove_var("LEAN_CTX_HOOK_BINARY");
            lean_ctx::core::governor_hosts::load_json(path)
        };
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let clean = install(&installed);

        // The same file after each other build registered itself as well.
        let mut grown = clean.clone();
        for binary in &renamed {
            let text = clean.to_string().replace(&installed, binary);
            let other: serde_json::Value = serde_json::from_str(&text).unwrap();
            for (event, entries) in other["hooks"].as_object().unwrap() {
                let target = grown["hooks"][event].as_array_mut().unwrap();
                target.extend(entries.as_array().unwrap().iter().cloned());
            }
        }
        let foreign = ["seamit hook".to_string(), format!("{wrapper} hook observe")];
        for events in grown["hooks"].as_object_mut().unwrap().values_mut() {
            for command in &foreign {
                events.as_array_mut().unwrap().push(if *agent == "cursor" {
                    serde_json::json!({"command": command, "matcher": "Shell"})
                } else {
                    serde_json::json!({"matcher": "Bash", "hooks": [{"type": "command", "command": command}]})
                });
            }
        }
        std::fs::write(path, grown.to_string()).unwrap();
        let healed = install(&installed);
        let again = install(&installed);
        results.push((*agent, clean, foreign, healed, again));
    }
    for (key, value) in saved {
        match value {
            Some(v) => lean_ctx::test_env::set_var(key, v),
            None => lean_ctx::test_env::remove_var(key),
        }
    }

    for (agent, clean, foreign, healed, again) in results {
        let text = healed.to_string();
        for binary in &renamed {
            assert!(!text.contains(binary.as_str()), "{agent}: {text}");
        }
        assert_eq!(healed, again, "{agent}: a second refresh changes nothing");
        let own = format!("{installed} hook ");
        for (event, entries) in clean["hooks"].as_object().unwrap() {
            let after = healed["hooks"][event].to_string();
            assert_eq!(
                after.matches(own.as_str()).count(),
                entries.to_string().matches(own.as_str()).count(),
                "{agent} {event}: one registration is left: {after}"
            );
            for command in &foreign {
                assert!(after.contains(command.as_str()), "{agent} {event}: {after}");
            }
        }
    }
}
