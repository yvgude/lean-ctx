// SPDX-License-Identifier: Apache-2.0
#[allow(clippy::wildcard_imports)]
use super::*;

#[test]
fn codex_chatgpt_proxy_artifact_detects_only_top_level_entries() {
    use CodexProxyState::*;
    // Incomplete ChatGPT subscription config is stale/broken.
    assert_eq!(
        classify_codex_proxy_entries("model_provider = \"leanctx-chatgpt\"\nmodel = \"gpt-5.5\"\n"),
        Artifact
    );
    assert_eq!(
        classify_codex_proxy_entries("model_provider = \"leanctx-chatgpt\"\n"),
        Artifact,
        "a provider pin without the backend rail is incomplete"
    );
    // backend-api override on the API-key rail breaks codex cloud/remote → artifact.
    assert_eq!(
        classify_codex_proxy_entries(
            "openai_base_url = \"http://127.0.0.1:8765/backend-api/codex\"\n"
        ),
        Artifact
    );
    // Bare chatgpt_base_url is incomplete; the generated provider block is
    // required with the top-level provider + rail.
    assert_eq!(
        classify_codex_proxy_entries("chatgpt_base_url = \"http://127.0.0.1:8765/backend-api/\"\n"),
        Artifact
    );
    assert_eq!(
        classify_codex_proxy_entries(
            "model_provider = \"leanctx-chatgpt\"\nchatgpt_base_url = \"http://127.0.0.1:8765/backend-api/\"\n"
        ),
        Artifact,
        "top-level pair without provider block is incomplete"
    );
    assert_eq!(
        classify_codex_proxy_entries(
            "model_provider = \"leanctx-chatgpt\"\nchatgpt_base_url = \"http://127.0.0.1:8765/backend-api/\"\n\n[model_providers.leanctx-chatgpt]\nbase_url = \"https://example.com/backend-api/codex\"\n"
        ),
        Artifact,
        "provider block must target the local proxy backend"
    );
    assert_eq!(
        classify_codex_proxy_entries(
            "model_provider = \"leanctx-chatgpt\"\nchatgpt_base_url = \"http://127.0.0.1:8765/backend-api/\"\n\n[model_providers.leanctx-chatgpt]\nbase_url = \"http://127.0.0.1:8765/backend-api/codex\"\n"
        ),
        OptInRouted
    );
    // The direct provider block keeps routed-era threads resumable and
    // routes nothing → native, so `doctor --fix` leaves it alone.
    assert_eq!(
        classify_codex_proxy_entries(
            "model = \"gpt-5.5\"\n\n[model_providers.leanctx-chatgpt]\nname = \"OpenAI\"\nbase_url = \"https://chatgpt.com/backend-api/codex\"\n"
        ),
        Native
    );
    // A routed block left behind without its pin is stale.
    assert_eq!(
        classify_codex_proxy_entries(
            "[model_providers.leanctx-chatgpt]\nbase_url = \"http://127.0.0.1:8765/backend-api/codex\"\n"
        ),
        Artifact
    );
    // Default provider → native.
    assert_eq!(
        classify_codex_proxy_entries("model_provider = \"openai\"\n"),
        Native
    );
    // API-key rail (/v1) is legitimate → native.
    assert_eq!(
        classify_codex_proxy_entries("openai_base_url = \"http://127.0.0.1:4444/v1\"\n"),
        Native
    );
    // A per-profile choice is the user's own → native.
    assert_eq!(
        classify_codex_proxy_entries(
            "model = \"gpt-5.5\"\n\n[profiles.proxy]\nmodel_provider = \"leanctx-chatgpt\"\n"
        ),
        Native
    );
}

#[test]
fn codex_desktop_note_is_informational_and_never_fails() {
    let note = codex_desktop_note();
    assert!(
        note.ok,
        "the Codex Desktop note is informational, never a failure"
    );
    assert!(
        note.detail.contains("ctx_shell") && note.detail.contains("every surface"),
        "note must steer users to the MCP tools as the reliable cross-surface path: {}",
        note.detail
    );
}

#[test]
fn antigravity_cli_hooks_note_is_informational_and_explains_gating() {
    let note = antigravity_cli_hooks_note();
    assert!(
        note.ok,
        "the Antigravity CLI gating note is informational, never a failure"
    );
    assert!(
        note.detail.contains("enable_json_hooks"),
        "note must name the server-side flag that gates hook execution: {}",
        note.detail
    );
    assert!(
        note.detail.contains("ctx_") && note.detail.contains("regardless"),
        "note must reassure that the MCP tools compress regardless: {}",
        note.detail
    );
}

#[test]
fn claude_flags_instructions_advertising_ctx_without_mcp_registration() {
    // GH #637 (second half) / GL #1139: a CLAUDE.md block advertising ctx_*
    // tools while no lean-ctx MCP server is registered strands the agent on
    // fallbacks that do not exist in the session. The combination must be
    // surfaced as its own failing check with a repair hint.
    let _lock = lean_ctx::core::data_dir::test_env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    // Hermetic config: the check consults rules_scope/rules_injection via
    // Config::load(); the developer's real config must not leak in.
    lean_ctx::test_env::set_var(
        "LEAN_CTX_CONFIG_DIR",
        home.join("cfg").to_string_lossy().to_string(),
    );
    let claude_dir = lean_ctx::core::editor_registry::claude_state_dir(home);
    std::fs::create_dir_all(&claude_dir).unwrap();
    std::fs::write(
        claude_dir.join("CLAUDE.md"),
        format!(
            "{}\n## lean-ctx\nctx_read guidance…\n{}\n",
            lean_ctx_hooks::hooks::agents::CLAUDE_MD_BLOCK_START,
            lean_ctx::core::rules_canonical::AGENTS_BLOCK_END
        ),
    )
    .unwrap();
    // No ~/.claude.json → MCP registration missing.

    let status = integration_claude(home, "/usr/local/bin/lean-ctx", "/tmp/data");
    let consistency = status
        .checks
        .iter()
        .find(|c| c.name == "Instructions/MCP consistency");
    let consistency =
        consistency.expect("block-without-MCP must produce the Instructions/MCP consistency check");
    assert!(!consistency.ok, "the combination is a failure, not a note");
    assert!(
        consistency.detail.contains("lean-ctx setup"),
        "detail must carry the repair hint: {}",
        consistency.detail
    );

    // With the MCP server registered the consistency check disappears.
    std::fs::write(
        lean_ctx::core::editor_registry::claude_mcp_json_path(home),
        r#"{"mcpServers":{"lean-ctx":{"command":"/usr/local/bin/lean-ctx","args":[]}}}"#,
    )
    .unwrap();
    let healthy = integration_claude(home, "/usr/local/bin/lean-ctx", "/tmp/data");
    assert!(
        !healthy
            .checks
            .iter()
            .any(|c| c.name == "Instructions/MCP consistency"),
        "registered MCP must suppress the consistency warning"
    );
    lean_ctx::test_env::remove_var("LEAN_CTX_CONFIG_DIR");
}

#[test]
fn hook_binary_refs_extracts_token_before_hook_keyword() {
    let content =
        r#"{"command": "/opt/lean-ctx hook rewrite"} {"command": "/opt/lean-ctx hook redirect"}"#;
    let refs = hook_binary_refs(content);
    assert_eq!(refs, vec!["/opt/lean-ctx", "/opt/lean-ctx"]);
}

#[test]
fn hook_binary_refs_empty_without_hook_invocation() {
    {
        let found = &hook_binary_refs(r#"{"command": "echo nothing here"}"#);
        assert!(found.is_empty(), "{found:?}");
    }
}

#[test]
fn hook_binary_refs_handles_minified_json() {
    // `serde_json::to_string` emits no spaces around keys/values; the binary
    // token must still be extracted cleanly. Regression: the whitespace-only
    // split used to capture the entire JSON prefix as the "binary".
    let content =
        r#"[{"hooks":[{"command":"lean-ctx hook rewrite"},{"command":"lean-ctx hook redirect"}]}]"#;
    assert_eq!(hook_binary_refs(content), vec!["lean-ctx", "lean-ctx"]);
}

// The reported Codex SessionStart failure: an extra entry ran a deleted
// temporary test binary (exit 127). Its name is not `lean-ctx`, so neither the
// stale-binary check nor setup touch it; doctor must still name it.
#[test]
fn hooks_running_a_deleted_program_are_reported_whoever_wrote_them() {
    let dir = tempfile::tempdir().unwrap();
    let present = dir.path().join("lean-ctx");
    std::fs::write(&present, "").unwrap();
    let gone = dir.path().join("leanctx-pro-hint-latency-r1/engine-5a87");
    let content = serde_json::json!({
        "hooks": {
            "SessionStart": [{
                "matcher": "startup|resume|clear",
                "hooks": [
                    {"command": format!("{} hook codex-session-start", present.display())},
                    {"command": format!("{} hook codex-session-start", gone.display())},
                    {"command": format!("\"{}\" --flag", gone.display())},
                    {"command": "lean-ctx hook observe"},
                    {"command": "echo /missing/but/an/argument"}
                ]
            }]
        }
    })
    .to_string();
    assert_eq!(
        missing_hook_programs(&content),
        vec![gone.display().to_string()]
    );

    let healthy = NamedCheck {
        name: "Codex hooks.json".to_string(),
        ok: true,
        detail: "ok".to_string(),
    };
    let checked = with_missing_programs(healthy, std::path::Path::new("/h/hooks.json"), &content);
    assert!(!checked.ok);
    assert!(checked.detail.contains("engine-5a87"), "{}", checked.detail);
    assert!(
        checked.detail.contains("/h/hooks.json"),
        "{}",
        checked.detail
    );
}

#[test]
fn quoted_windows_drive_paths_count_as_absolute_programs() {
    let content = serde_json::json!({
        "hooks": {"PreToolUse": [{"hooks": [
            {"command": r#""Z:\nowhere\lean ctx\engine.exe" hook codex-pretooluse"#}
        ]}]}
    })
    .to_string();
    assert_eq!(
        missing_hook_programs(&content),
        vec![r"Z:\nowhere\lean ctx\engine.exe".to_string()]
    );
}

#[test]
fn quoted_windows_hook_paths_keep_the_complete_binary() {
    let binary = r"C:\Program Files\LeanCTX\lean-ctx.exe";
    let command = format!("\"{binary}\" hook codex-session-start");
    let json = serde_json::to_string(&serde_json::json!({ "command": command })).unwrap();
    assert_eq!(hook_binary_refs(&json), vec![binary]);
    assert!(stale_hook_binary(&json, binary).is_none());
    assert_eq!(hook_binary_refs(&command), vec![binary]);
}

#[test]
fn custom_binary_with_a_codex_operation_is_not_lean_ctx_owned() {
    for operation in [
        "codex-pretooluse",
        "codex-pretooluse-custom",
        "codex-session-start",
    ] {
        let json = serde_json::to_string(&serde_json::json!({
            "command": format!("/custom/guard hook {operation}")
        }))
        .unwrap();
        {
            let found = &hook_binary_refs(&json);
            assert!(found.is_empty(), "{found:?}");
        }
    }
}

#[test]
fn raw_shell_mentions_are_not_hook_binary_references() {
    for command in [
        "echo /old/lean-ctx hook rewrite",
        "\"echo\" \"/old/lean-ctx\" hook codex-session-start",
        "/custom/lean-ctx-wrapper hook rewrite",
    ] {
        assert!(hook_binary_refs(command).is_empty(), "{command}");
    }
}

#[test]
fn nested_description_strings_are_not_hook_commands() {
    let content = serde_json::json!({
        "notes": ["/old/lean-ctx hook rewrite"],
        "hooks": [{"command": "/current/lean-ctx hook codex-session-start"}]
    })
    .to_string();
    assert_eq!(hook_binary_refs(&content), vec!["/current/lean-ctx"]);
}

#[test]
fn stale_hook_binary_accepts_minified_bare_command() {
    let content = r#"[{"hooks":[{"command":"lean-ctx hook rewrite"}]}]"#;
    assert!(stale_hook_binary(content, "/anything/lean-ctx").is_none());
}

#[test]
fn stale_hook_binary_flags_minified_foreign_path() {
    let content = r#"[{"hooks":[{"command":"/old/install/lean-ctx hook rewrite"}]}]"#;
    assert_eq!(
        stale_hook_binary(content, "/current/lean-ctx").as_deref(),
        Some("/old/install/lean-ctx")
    );
}

#[test]
fn stale_hook_binary_flags_foreign_path() {
    let content = r#""/nonexistent/old/lean-ctx hook rewrite""#;
    let stale = stale_hook_binary(content, "/current/install/lean-ctx");
    assert_eq!(stale.as_deref(), Some("/nonexistent/old/lean-ctx"));
}

#[test]
fn stale_hook_binary_accepts_current_binary() {
    let bin = "/current/install/lean-ctx";
    let content = format!(r#""{bin} hook rewrite""#);
    assert!(stale_hook_binary(&content, bin).is_none());
}

#[test]
fn stale_codex_hook_is_not_hidden_by_a_current_hook() {
    let binary = "/current/install/lean-ctx";
    let stale = "/private/tmp/leanctx-check/lean-ctx";
    for commands in [
        vec![
            format!("{binary} hook codex-session-start"),
            format!("{stale} hook codex-session-start"),
        ],
        vec![
            format!("{stale} hook codex-pretooluse"),
            format!("{binary} hook codex-pretooluse"),
        ],
    ] {
        let content = serde_json::to_string(&serde_json::json!({
            "hooks": commands.into_iter().map(|command| {
                serde_json::json!({ "command": command })
            }).collect::<Vec<_>>()
        }))
        .unwrap();
        assert_eq!(stale_hook_binary(&content, binary).as_deref(), Some(stale));
    }
}

#[test]
fn stale_hook_binary_accepts_bare_path_command() {
    // The bare `lean-ctx` PATH form is always considered current.
    let content = r#""lean-ctx hook rewrite""#;
    assert!(stale_hook_binary(content, "/anything/lean-ctx").is_none());
}

/// #708: a configured verbatim hook binary ($HOME/... synced across machines)
/// is the expected command — doctor must not flag it stale, or --fix would
/// rewrite it back to an absolute path and restart the sync ping-pong.
#[test]
fn stale_hook_binary_accepts_configured_portable_override() {
    let _lock = lean_ctx::core::data_dir::test_env_lock();
    lean_ctx::test_env::set_var("LEAN_CTX_HOOK_BINARY", "$HOME/.local/bin/lean-ctx");
    let content = r#""$HOME/.local/bin/lean-ctx hook rewrite""#;
    assert!(stale_hook_binary(content, "/machine/abs/lean-ctx").is_none());
    lean_ctx::test_env::remove_var("LEAN_CTX_HOOK_BINARY");

    // Without the override the same content IS stale — the acceptance is
    // strictly opt-in.
    assert_eq!(
        stale_hook_binary(content, "/machine/abs/lean-ctx").as_deref(),
        Some("$HOME/.local/bin/lean-ctx")
    );
}

#[test]
fn finalize_hook_check_reports_drift_missing_and_stale() {
    let p = std::path::Path::new("/tmp/hooks.json");

    let missing = finalize_hook_check("Hooks", p, false, None);
    assert!(!missing.ok);
    assert!(missing.detail.contains("drift"));

    let stale = finalize_hook_check("Hooks", p, true, Some("/old/lean-ctx".to_string()));
    assert!(!stale.ok);
    assert!(stale.detail.contains("stale binary"));
    assert!(stale.detail.contains("setup --fix"));

    let healthy = finalize_hook_check("Hooks", p, true, None);
    assert!(healthy.ok);
    assert!(healthy.detail.contains("ok"));
}

#[test]
fn check_antigravity_cli_verifies_self_contained_bundle() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path();
    let plugin_dir = lean_ctx_hooks::hooks::agents::antigravity_cli_plugin_dir(home);
    std::fs::create_dir_all(plugin_dir.join("hooks")).unwrap();

    std::fs::write(
        plugin_dir.join("plugin.json"),
        r#"{"name":"lean-ctx","version":"0.0.1"}"#,
    )
    .unwrap();
    std::fs::write(
        plugin_dir.join("hooks").join("hooks.json"),
        r#"{"hooks":{"PostToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"lean-ctx hook observe"}]}]}}"#,
    )
    .unwrap();
    // The self-contained, spec-compliant piece (#284): plugin-local MCP config.
    std::fs::write(
        plugin_dir.join("mcp_config.json"),
        r#"{"mcpServers":{"lean-ctx":{"command":"lean-ctx"}}}"#,
    )
    .unwrap();
    let cfg_dir = lean_ctx_hooks::hooks::agents::antigravity_cli_config_dir(home);
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("import_manifest.json"),
        r#"{"imports":[{"name":"lean-ctx"}]}"#,
    )
    .unwrap();

    let full = check_antigravity_cli_hooks(home, "lean-ctx", true);
    assert!(
        full.ok,
        "full self-contained bundle must pass: {}",
        full.detail
    );

    // Drop the plugin-local mcp_config.json -> the check must fail and name it
    // (so `doctor --fix`, which re-runs the installer, knows what to repair).
    std::fs::remove_file(plugin_dir.join("mcp_config.json")).unwrap();
    let drift = check_antigravity_cli_hooks(home, "lean-ctx", true);
    assert!(!drift.ok, "missing plugin-local mcp_config.json must fail");
    assert!(
        drift.detail.contains("mcp_config.json"),
        "detail must point at the missing mcp_config.json: {}",
        drift.detail
    );

    // GH #2335: with `auto_update_mcp = false` the installer writes no plugin
    // mcp_config.json, so its absence is not drift.
    let manual = check_antigravity_cli_hooks(home, "lean-ctx", false);
    assert!(
        manual.ok,
        "auto_update_mcp = false must not fail: {}",
        manual.detail
    );
    assert!(
        manual.detail.contains(MCP_MANUAL_DETAIL),
        "{}",
        manual.detail
    );

    // The hooks are still verified with MCP wiring off.
    std::fs::write(
        plugin_dir.join("hooks").join("hooks.json"),
        r#"{"hooks":{"PostToolUse":[]}}"#,
    )
    .unwrap();
    assert!(!check_antigravity_cli_hooks(home, "lean-ctx", false).ok);
}

/// GH #2335: a failing MCP wiring check is ok (managed manually) when MCP
/// auto-wiring is off, unchanged when it is on; a passing check stays as is.
#[test]
fn mcp_wiring_check_honours_auto_update_mcp() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("mcp.json");
    let codex = dir.path().join("config.toml");
    std::fs::write(&codex, "model = \"o4\"\n").unwrap();

    for failing in [
        check_mcp_json(&missing, "lean-ctx", "/tmp/data"),
        check_codex_toml(&codex, "lean-ctx"),
    ] {
        assert!(!failing.ok, "{}", failing.detail);
        let name = failing.name.clone();
        let detail = failing.detail.clone();
        let owned = mcp_wiring_check(
            NamedCheck {
                name: name.clone(),
                ok: false,
                detail: detail.clone(),
            },
            true,
        );
        assert!(!owned.ok, "auto_update_mcp = true keeps failing: {name}");
        assert_eq!(owned.detail, detail);

        let manual = mcp_wiring_check(failing, false);
        assert!(manual.ok, "{name}: {}", manual.detail);
        assert_eq!(manual.name, name);
        assert!(
            manual.detail.starts_with(MCP_MANUAL_DETAIL),
            "{}",
            manual.detail
        );
        assert!(manual.detail.contains(&detail), "{}", manual.detail);
    }

    std::fs::write(&codex, "[mcp_servers.lean-ctx]\ncommand = \"lean-ctx\"\n").unwrap();
    let healthy = mcp_wiring_check(check_codex_toml(&codex, "lean-ctx"), false);
    assert!(healthy.ok);
    assert!(healthy.detail.starts_with("ok"), "{}", healthy.detail);
}

/// GH #2335: the Gemini check needs the MCP entry's `trust` flag only while
/// lean-ctx owns MCP wiring; hooks and scripts are checked either way.
#[test]
fn gemini_check_skips_mcp_trust_when_auto_update_mcp_is_off() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path();
    let gemini = home.join(".gemini");
    std::fs::create_dir_all(gemini.join("hooks")).unwrap();
    std::fs::write(gemini.join("hooks/lean-ctx-rewrite-gemini.sh"), "").unwrap();
    std::fs::write(gemini.join("hooks/lean-ctx-redirect-gemini.sh"), "").unwrap();
    std::fs::write(
        gemini.join("settings.json"),
        r#"{"hooks":{"BeforeTool":[{"hooks":[{"type":"command","command":"lean-ctx hook rewrite"},{"type":"command","command":"lean-ctx hook redirect"}]}]}}"#,
    )
    .unwrap();

    assert!(
        !check_gemini_trust_and_hooks(home, "lean-ctx", true).ok,
        "no trusted MCP entry fails while lean-ctx owns MCP wiring"
    );
    assert!(check_gemini_trust_and_hooks(home, "lean-ctx", false).ok);

    std::fs::remove_file(gemini.join("hooks/lean-ctx-redirect-gemini.sh")).unwrap();
    assert!(
        !check_gemini_trust_and_hooks(home, "lean-ctx", false).ok,
        "hook scripts are still required with MCP wiring off"
    );
}

#[test]
fn check_cursor_hooks_detects_stale_binary() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("hooks.json");
    std::fs::write(
        &path,
        r#"{
  "hooks": {
"preToolUse": [
  { "matcher": "Shell", "command": "/old/bin/lean-ctx hook rewrite" },
  { "matcher": "Read|Grep", "command": "/old/bin/lean-ctx hook redirect" }
]
  }
}"#,
    )
    .unwrap();
    let check = check_cursor_hooks(&path, "/new/bin/lean-ctx");
    assert!(!check.ok, "stale binary path must fail the hook check");
    assert!(check.detail.contains("stale binary"));
}

#[test]
fn check_cursor_hooks_ok_for_bare_command() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("hooks.json");
    std::fs::write(
        &path,
        r#"{
  "hooks": {
"preToolUse": [
  { "matcher": "Shell", "command": "lean-ctx hook rewrite" },
  { "matcher": "Read|Grep", "command": "lean-ctx hook redirect" }
]
  }
}"#,
    )
    .unwrap();
    let check = check_cursor_hooks(&path, "/new/bin/lean-ctx");
    assert!(
        check.ok,
        "bare lean-ctx command is PATH-resolved and current"
    );
}

#[test]
fn check_codex_toml_detects_missing_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    let check = check_codex_toml(&path, "lean-ctx");
    assert!(!check.ok);
    assert!(check.detail.contains("missing"));
}

#[test]
fn check_codex_toml_accepts_legacy_empty_args() {
    // The pre-3.9.20 writers emitted `args = []`, and that config still works:
    // a bare `lean-ctx` starts the stdio server. Calling it drift would give
    // every existing Codex user a red check and a `--fix` that rewrites a
    // working file — the #1596 failure mode.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "[mcp_servers.lean-ctx]\ncommand = \"lean-ctx\"\nargs = []\n",
    )
    .unwrap();
    let check = check_codex_toml(&path, "lean-ctx");
    assert!(check.ok);
    assert!(check.detail.contains("ok"));
}

#[test]
fn check_codex_toml_accepts_absent_args() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[mcp_servers.lean-ctx]\ncommand = \"lean-ctx\"\n").unwrap();
    let check = check_codex_toml(&path, "lean-ctx");
    assert!(check.ok);
    assert!(check.detail.contains("ok"));
}

#[test]
fn check_codex_toml_flags_args_that_replace_the_entry_point() {
    // Neither bare nor `mcp`: this one really would not start the server.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "[mcp_servers.lean-ctx]\ncommand = \"lean-ctx\"\nargs = [\"dashboard\"]\n",
    )
    .unwrap();
    let check = check_codex_toml(&path, "lean-ctx");
    assert!(!check.ok);
    assert!(check.detail.contains("drift"));
}

#[test]
fn check_codex_toml_ok_with_mcp_arg() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "[mcp_servers.lean-ctx]\ncommand = \"lean-ctx\"\nargs = [\"mcp\"]\n",
    )
    .unwrap();
    let check = check_codex_toml(&path, "lean-ctx");
    assert!(check.ok);
    assert!(check.detail.contains("ok"));
}

const SPACED_EXE: &str =
    "C:/Users/u/AppData/Local/Author Software/node_modules/lean-ctx-bin/bin/lean-ctx.exe";

#[test]
fn quoted_spaced_hook_binary_is_current() {
    let content = serde_json::json!([{"hooks": [
        {"type": "command", "command": format!("\"{SPACED_EXE}\" hook observe")}
    ]}])
    .to_string();
    assert_eq!(hook_binary_refs(&content), vec![SPACED_EXE.to_string()]);
    assert!(stale_hook_binary(&content, SPACED_EXE).is_none());
}

#[test]
fn exec_form_hook_binary_is_recognised() {
    let content = serde_json::json!([{"hooks": [
        {"type": "command", "command": SPACED_EXE, "args": ["hook", "observe"]}
    ]}])
    .to_string();
    assert_eq!(hook_binary_refs(&content), vec![SPACED_EXE.to_string()]);
    assert!(stale_hook_binary(&content, SPACED_EXE).is_none());
    let lines = hook_command_lines(&serde_json::from_str(&content).unwrap());
    assert_eq!(lines, format!("\"{SPACED_EXE}\" hook observe\n"));
}

#[test]
fn unquoted_spaced_hook_binary_is_stale() {
    let content = serde_json::json!([{"hooks": [
        {"type": "command", "command": format!("{SPACED_EXE} hook observe")}
    ]}])
    .to_string();
    let stale = stale_hook_binary(&content, SPACED_EXE).expect("split path must be stale");
    assert!(stale.contains("unquoted path with a space"), "{stale}");
}

#[test]
fn hook_program_keeps_quoted_path() {
    assert_eq!(
        hook_program(&format!("\"{SPACED_EXE}\" hook observe")),
        format!("\"{SPACED_EXE}\"")
    );
    assert_eq!(
        hook_program("/usr/bin/lean-ctx hook observe"),
        "/usr/bin/lean-ctx"
    );
}
