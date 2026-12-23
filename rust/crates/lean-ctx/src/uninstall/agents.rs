// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::path::{Path, PathBuf};

use super::parsers::{
    remove_lean_ctx_block, remove_lean_ctx_from_json, remove_lean_ctx_from_toml,
    remove_lean_ctx_from_yaml, remove_lean_ctx_login_block,
};
use super::{
    backup_before_modify, copilot_instructions_path, remove_marked_block, safe_remove, safe_write,
    safe_write_rules, shorten,
};

pub(super) fn remove_project_agent_files(dry_run: bool) -> bool {
    let cwd = std::env::current_dir().unwrap_or_default();
    let agents = cwd.join("AGENTS.md");
    let lean_ctx_md = cwd.join("LEAN-CTX.md");

    const START: &str = lean_ctx::core::rules_canonical::START_MARK;
    const END: &str = lean_ctx::core::rules_canonical::END_MARK;
    const OWNED: &str = lean_ctx::core::rules_canonical::PROJECT_LEAN_CTX_OWNED_MARKER;

    let mut removed = false;

    // AGENTS.md: surgical marker-based removal (already correct)
    if agents.exists()
        && let Ok(content) = fs::read_to_string(&agents)
        && content.contains(START)
    {
        let cleaned = remove_marked_block(&content, START, END);
        if lean_ctx::marked_block::contains_marker_line(&cleaned, START) {
            leftover!("Project AGENTS.md has `{START}` without `{END}`; remove that block by hand");
        }
        if cleaned != content {
            backup_before_modify(&agents, dry_run);
            if let Err(e) = safe_write(&agents, &content, &cleaned, dry_run) {
                leftover!("Failed to update project AGENTS.md: {e}");
            } else {
                let verb = if dry_run { "Would remove" } else { "✓" };
                println!("  {verb} Project: removed lean-ctx block from AGENTS.md");
                removed = true;
            }
        }
    }

    // LEAN-CTX.md: only delete if we own it
    if lean_ctx_md.exists()
        && let Ok(content) = fs::read_to_string(&lean_ctx_md)
        && content.contains(OWNED)
    {
        if let Err(e) = safe_remove(&lean_ctx_md, dry_run) {
            leftover!("Failed to remove project LEAN-CTX.md: {e}");
        } else {
            let verb = if dry_run { "Would remove" } else { "✓" };
            println!("  {verb} Project: removed LEAN-CTX.md");
            removed = true;
        }
    }

    // Dedicated lean-ctx files in project: safe to delete entirely
    let dedicated_project_files = [
        ".kiro/steering/lean-ctx.md",
        ".cursor/rules/lean-ctx.mdc",
        ".claude/rules/lean-ctx.md",
        ".codebuddy/rules/lean-ctx.md",
    ];
    for rel in &dedicated_project_files {
        let path = cwd.join(rel);
        if path.exists()
            && let Ok(content) = fs::read_to_string(&path)
            && content.contains("lean-ctx")
        {
            let _ = safe_remove(&path, dry_run);
            let verb = if dry_run { "Would remove" } else { "✓" };
            println!("  {verb} Project: removed {rel}");
            removed = true;
        }
    }

    // Shared project files: surgically remove lean-ctx content, keep user content
    let shared_project_files = [
        ".cursorrules",
        ".windsurfrules",
        ".clinerules",
        // #555: lean-ctx writes a marked block into the repo Copilot instructions.
        ".github/copilot-instructions.md",
    ];
    for rel in &shared_project_files {
        let path = cwd.join(rel);
        if !path.exists() {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        if !content.contains("lean-ctx") {
            continue;
        }

        let cleaned = remove_lean_ctx_section_from_rules(&content);
        if cleaned
            .lines()
            .any(|line| line.trim_start().starts_with("<!-- lean-ctx-rules"))
        {
            leftover!("A lean-ctx block in {rel} has no end line; remove it by hand");
        }
        if cleaned.trim() == content.trim() {
            continue;
        }
        if cleaned.trim().is_empty() {
            backup_before_modify(&path, dry_run);
            if let Err(e) = safe_remove(&path, dry_run) {
                leftover!("Failed to remove project {rel}: {e}");
                continue;
            }
            let verb = if dry_run { "Would remove" } else { "✓" };
            println!("  {verb} Project: removed {rel}");
        } else {
            backup_before_modify(&path, dry_run);
            if let Err(e) = safe_write(&path, &content, &cleaned, dry_run) {
                leftover!("Failed to update project {rel}: {e}");
                continue;
            }
            let verb = if dry_run { "Would clean" } else { "✓" };
            println!("  {verb} Project: removed lean-ctx content from {rel}");
        }
        removed = true;
    }

    // Project-level MCP/hook JSON files: surgically remove lean-ctx entries
    for (rel, label) in [
        (".vscode/mcp.json", "Project .vscode/mcp.json"),
        (".github/mcp.json", "Project .github/mcp.json"),
        (
            ".github/hooks/hooks.json",
            "Project .github/hooks/hooks.json",
        ),
    ] {
        let path = cwd.join(rel);
        if !path.exists() {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        if !content.contains("lean-ctx") {
            continue;
        }
        backup_before_modify(&path, dry_run);
        // These files use standard MCP JSON format — try hook cleanup which handles both
        removed |= apply_hook_cleanup(&path, label, &content, dry_run);
    }

    // Project-level .claude/settings.local.json: surgically remove lean-ctx hooks
    let claude_settings = cwd.join(".claude/settings.local.json");
    if claude_settings.exists()
        && let Ok(content) = fs::read_to_string(&claude_settings)
        && content.contains("lean-ctx")
    {
        backup_before_modify(&claude_settings, dry_run);
        removed |= apply_hook_cleanup(
            &claude_settings,
            "Project .claude/settings.local.json",
            &content,
            dry_run,
        );
    }

    // Project-level .codebuddy/settings.local.json: surgically remove lean-ctx hooks
    let codebuddy_settings = cwd.join(".codebuddy/settings.local.json");
    if codebuddy_settings.exists()
        && let Ok(content) = fs::read_to_string(&codebuddy_settings)
        && content.contains("lean-ctx")
    {
        backup_before_modify(&codebuddy_settings, dry_run);
        removed |= apply_hook_cleanup(
            &codebuddy_settings,
            "Project .codebuddy/settings.local.json",
            &content,
            dry_run,
        );
    }

    removed
}

/// Remove the lean-ctx section from .cursorrules / .windsurfrules / .clinerules.
/// These files have lean-ctx content appended starting with the canonical
/// `START_MARK` comment. The content has no end marker, so we remove from
/// the marker to the end of the lean-ctx block (next heading or end of file).
pub(super) fn remove_lean_ctx_section_from_rules(content: &str) -> String {
    // If the file has the HTML comment markers, use marker-based removal.
    // Check both new (`START_MARK`) and old (`<!-- lean-ctx-rules-`) formats.
    const MARKER_END: &str = lean_ctx::core::rules_canonical::END_MARK;
    if content.contains(lean_ctx::core::rules_canonical::START_MARK) {
        return remove_marked_block(
            content,
            lean_ctx::core::rules_canonical::START_MARK,
            MARKER_END,
        );
    }
    if content.contains("<!-- lean-ctx-rules-") {
        return lean_ctx::marked_block::remove_blocks_where(
            content,
            |line| line.starts_with("<!-- lean-ctx-rules-"),
            |line| line == MARKER_END || line == lean_ctx::core::rules_canonical::AGENTS_BLOCK_END,
        );
    }

    // Otherwise, remove from `# Context Engineering Layer` heading to end of file
    // or next non-lean-ctx heading.
    let heading = "# Context Engineering Layer";
    let mut out = String::with_capacity(content.len());
    let mut in_block = false;

    for line in content.lines() {
        if !in_block && line.trim() == heading {
            in_block = true;
            continue;
        }
        if in_block {
            if line.starts_with('#') && line.trim() != heading {
                in_block = false;
                out.push_str(line);
                out.push('\n');
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }

    // Trim trailing whitespace added by separation
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

// ---------------------------------------------------------------------------
// Shell hook removal
// ---------------------------------------------------------------------------

pub(super) fn remove_shell_hook(home: &Path, dry_run: bool) -> bool {
    let shell = std::env::var("SHELL").unwrap_or_default();
    let mut removed = false;

    if dry_run {
        println!("  Would remove shell hook dropin files (.zshenv.d, .bashenv.d)");
    } else {
        lean_ctx::shell_hook::uninstall_all(false);
    }

    let rc_files: Vec<PathBuf> = vec![
        home.join(".zshrc"),
        home.join(".bashrc"),
        // Bash login profiles: may carry the "source ~/.bashrc" snippet init_posix adds.
        home.join(".bash_profile"),
        home.join(".bash_login"),
        home.join(".profile"),
        home.join(".config/fish/config.fish"),
        #[cfg(windows)]
        home.join("Documents/PowerShell/Microsoft.PowerShell_profile.ps1"),
    ];

    for rc in &rc_files {
        if !rc.exists() {
            continue;
        }
        let content = match lean_ctx::config_io::read_existing_config(rc) {
            Ok(content) => content.unwrap_or_default(),
            Err(e) => {
                // Only a file that can hold the hook is worth a report.
                if fs::read(rc).map_or(true, |b| String::from_utf8_lossy(&b).contains("lean-ctx")) {
                    leftover!("Shell hook not removed: {e}");
                }
                continue;
            }
        };
        if !content.contains("lean-ctx") {
            continue;
        }

        let is_legacy = !content.contains("# lean-ctx shell hook — end");
        let mut cleaned = remove_lean_ctx_block(&content);
        cleaned = remove_lean_ctx_login_block(&cleaned);
        if cleaned.lines().any(|line| {
            let line = line.trim_start();
            line.starts_with(super::parsers::LOGIN_BLOCK_BEGIN)
                || crate::cli::is_hook_header(line.trim_end())
        }) {
            leftover!(
                "A lean-ctx block in {} has no end line; remove it by hand",
                shorten(rc, home)
            );
        }
        if cleaned.trim() != content.trim() {
            let written = if dry_run {
                Ok(None)
            } else {
                lean_ctx::config_io::write_edited_keep_mode(rc, Some(&content), &cleaned)
            };
            match written {
                Err(e) => leftover!("Failed to update {}: {}", rc.display(), e),
                Ok(backup) => {
                    let short = shorten(rc, home);
                    let verb = if dry_run { "Would remove" } else { "✓" };
                    println!("  {verb} Shell hook removed from {short}");
                    if let Some(backup) = backup {
                        println!("    Backup: {}", shorten(&backup, home));
                    }
                    if is_legacy {
                        println!(
                            "    ⚠ Legacy hook (no end marker) — please review {short} manually"
                        );
                    }
                    removed = true;
                }
            }
        }
    }

    let hook_files = [
        "shell-hook.zsh",
        "shell-hook.bash",
        "shell-hook.fish",
        "shell-hook.ps1",
    ];
    let lc_dir = home.join(".lean-ctx");
    for f in &hook_files {
        let path = lc_dir.join(f);
        if path.exists() {
            let _ = safe_remove(&path, dry_run);
            let verb = if dry_run { "Would remove" } else { "✓" };
            println!("  {verb} Removed ~/.lean-ctx/{f}");
            removed = true;
        }
    }

    // The opt-in prompt segment (`init --prompt`) has its own rc block.
    removed |= crate::cli::prompt_init::uninstall(home, dry_run);

    if !removed && !shell.is_empty() {
        println!("  · No shell hook found");
    }

    removed
}

// ---------------------------------------------------------------------------
// MCP config removal (JSON / YAML / TOML)
// ---------------------------------------------------------------------------

pub(super) fn remove_mcp_configs(home: &Path, dry_run: bool) -> bool {
    let claude_cfg_dir_json = std::env::var("CLAUDE_CONFIG_DIR").ok().map_or_else(
        || PathBuf::from("/nonexistent"),
        |d| PathBuf::from(d).join(".claude.json"),
    );
    let codebuddy_cfg_dir_json = std::env::var("CODEBUDDY_CONFIG_DIR").ok().map_or_else(
        || PathBuf::from("/nonexistent"),
        |d| PathBuf::from(d).join(".codebuddy.json"),
    );
    let mut configs: Vec<(&str, PathBuf)> = vec![
        ("Cursor", home.join(".cursor/mcp.json")),
        ("Claude Code (config dir)", claude_cfg_dir_json),
        ("Claude Code (home)", home.join(".claude.json")),
        ("CodeBuddy (config dir)", codebuddy_cfg_dir_json),
        ("CodeBuddy (home)", home.join(".codebuddy.json")),
        ("Windsurf", home.join(".codeium/windsurf/mcp_config.json")),
        ("Gemini CLI", home.join(".gemini/settings.json")),
        (
            "Gemini CLI (legacy)",
            home.join(".gemini/settings/mcp.json"),
        ),
        (
            "Antigravity",
            home.join(".gemini/antigravity/mcp_config.json"),
        ),
        (
            "Antigravity CLI",
            home.join(".gemini/antigravity-cli/mcp_config.json"),
        ),
        (
            "Codex CLI",
            lean_ctx::core::home::resolve_codex_dir()
                .unwrap_or_else(|| home.join(".codex"))
                .join("config.toml"),
        ),
        ("Grok", home.join(".grok/config.toml")),
        // #1402: install writes exactly one of these two, so uninstall visits
        // both — otherwise a lean-ctx entry survives in whichever file was the
        // active one at install time.
        ("CodeWhale", home.join(".codewhale/mcp.json")),
        ("CodeWhale (legacy)", home.join(".deepseek/mcp.json")),
        // #2198: Muse Code user settings; only the `lean-ctx` server entry is
        // removed — `schema_version` and the user's servers stay.
        (
            "Muse Code",
            lean_ctx::core::editor_registry::muse_settings_path(home),
        ),
        // #1585: OpenCode accepts either name. Uninstall visits both so a
        // lean-ctx entry is never left behind in the file we did not install to.
        ("OpenCode", home.join(".config/opencode/opencode.json")),
        (
            "OpenCode (jsonc)",
            home.join(".config/opencode/opencode.jsonc"),
        ),
        ("Qwen Code", home.join(".qwen/settings.json")),
        ("Qwen Code (legacy)", home.join(".qwen/mcp.json")),
        ("Trae", home.join(".trae/mcp.json")),
        ("Amazon Q Developer", home.join(".aws/amazonq/default.json")),
        (
            "Amazon Q Developer (legacy)",
            home.join(".aws/amazonq/mcp.json"),
        ),
        ("JetBrains IDEs", home.join(".jb-mcp.json")),
        ("AWS Kiro", home.join(".kiro/settings/mcp.json")),
        ("Verdent", home.join(".verdent/mcp.json")),
        ("Amp", home.join(".config/amp/settings.json")),
        ("Crush", home.join(".config/crush/crush.json")),
        ("Pi Coding Agent", home.join(".pi/agent/mcp.json")),
        ("Cline", lean_ctx::core::editor_registry::cline_mcp_path()),
        ("Roo Code", lean_ctx::core::editor_registry::roo_mcp_path()),
        ("Hermes Agent", home.join(".hermes/config.yaml")),
        (
            "Goose",
            lean_ctx::core::editor_registry::goose_config_dir(home).join("config.yaml"),
        ),
        ("OpenClaw", home.join(".openclaw/openclaw.json")),
        ("Augment CLI", home.join(".augment/settings.json")),
        (
            "Augment VS Code",
            lean_ctx::core::editor_registry::augment_vscode_mcp_path(home),
        ),
        ("Qoder", home.join(".qoder/mcp.json")),
        (
            "Qoder CLI",
            lean_ctx::core::editor_registry::qodercli_settings_path(home),
        ),
        ("QoderWork", home.join(".qoderwork/mcp.json")),
        ("Aider", home.join(".aider/mcp.json")),
        ("Continue", home.join(".continue/mcp.json")),
        ("Neovim (mcphub)", home.join(".config/mcphub/servers.json")),
        ("Emacs", home.join(".emacs.d/mcp.json")),
        ("Sublime Text", home.join(".config/sublime-text/mcp.json")),
        ("Copilot CLI", home.join(".copilot/mcp-config.json")),
    ];

    // Add platform-specific paths (Qoder macOS Application Support etc.)
    for path in lean_ctx::core::editor_registry::qoder_all_mcp_paths(home) {
        if !configs.iter().any(|(_, p)| *p == path) {
            configs.push(("Qoder", path));
        }
    }

    let mut removed = false;

    for (name, path) in &configs {
        if !path.exists() {
            continue;
        }
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        if !content.contains("lean-ctx") {
            continue;
        }

        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let is_yaml = ext == "yaml" || ext == "yml";
        let is_toml = ext == "toml";

        let cleaned = if is_yaml {
            Some(remove_lean_ctx_from_yaml(&content))
        } else if is_toml {
            Some(remove_lean_ctx_from_toml(&content))
        } else {
            let mut cleaned = remove_lean_ctx_from_json(&content);
            // OpenClaw (GitHub #390): a leftover empty `mcpServers` object
            // still fails the strict 2026.6.1 validator — drop it entirely.
            if *name == "OpenClaw"
                && let Some(ref c) = cleaned
                && let Some(stripped) =
                    super::parsers::remove_empty_json_object_key(c, "mcpServers")
            {
                cleaned = Some(stripped);
            }
            // OpenCode: also clean up shadow-mode permission denies (read/grep/glob/bash)
            // that lean-ctx may have set via `apply_shadow_permissions` — they don't
            // contain "lean-ctx" so the generic JSON cleanup above won't touch them.
            if *name == "OpenCode"
                && let Some(ref c) = cleaned
                && let Some(stripped) = remove_shadow_permissions_from_json(c)
            {
                cleaned = Some(stripped);
            }
            cleaned
        };

        if let Some(cleaned) = cleaned {
            backup_before_modify(path, dry_run);
            if let Err(e) = safe_write(path, &content, &cleaned, dry_run) {
                leftover!("Failed to update {} config: {}", name, e);
            } else {
                let verb = if dry_run { "Would update" } else { "✓" };
                println!("  {verb} MCP config removed from {name}");
                removed = true;
            }
        }
    }

    // Zed: uses `context_servers` key — handled by remove_lean_ctx_from_json
    let zed_path = lean_ctx::core::editor_registry::zed_settings_path(home);
    if zed_path.exists()
        && let Ok(content) = fs::read_to_string(&zed_path)
        && content.contains("lean-ctx")
    {
        backup_before_modify(&zed_path, dry_run);
        if let Some(cleaned) = remove_lean_ctx_from_json(&content) {
            if let Err(e) = safe_write(&zed_path, &content, &cleaned, dry_run) {
                leftover!("Failed to update Zed config: {e}");
            } else {
                let verb = if dry_run { "Would update" } else { "✓" };
                println!("  {verb} MCP config removed from Zed");
                removed = true;
            }
        }
    }

    for (vscode_path, label) in [
        (
            lean_ctx::core::editor_registry::vscode_mcp_path(),
            "VS Code / Copilot",
        ),
        (
            lean_ctx::core::editor_registry::vscode_insiders_mcp_path(),
            "VS Code Insiders",
        ),
    ] {
        if vscode_path.exists()
            && let Ok(content) = fs::read_to_string(&vscode_path)
            && content.contains("lean-ctx")
            && let Some(cleaned) = remove_lean_ctx_from_json(&content)
        {
            backup_before_modify(&vscode_path, dry_run);
            if let Err(e) = safe_write(&vscode_path, &content, &cleaned, dry_run) {
                leftover!("Failed to update {label} config: {e}");
            } else {
                let verb = if dry_run { "Would update" } else { "✓" };
                println!("  {verb} MCP config removed from {label}");
                removed = true;
            }
        }
    }

    removed
}

// ---------------------------------------------------------------------------
// Plan mode settings cleanup
// ---------------------------------------------------------------------------

pub(super) fn remove_plan_mode_settings(_home: &Path, dry_run: bool) -> bool {
    let mut removed = false;

    // VS Code settings.json: remove lean-ctx plan tools from additionalTools array
    if let Some(vscode_settings) =
        lean_ctx::core::editor_registry::plan_mode::vscode_settings_path()
        && vscode_settings.exists()
        && let Ok(content) = fs::read_to_string(&vscode_settings)
        && content.contains("lean-ctx")
        && let Ok(mut parsed) = lean_ctx::core::jsonc::parse_jsonc(&content)
    {
        let mut modified = false;
        let key = "github.copilot.chat.planAgent.additionalTools";
        if let Some(tools) = parsed.get_mut(key).and_then(|t| t.as_array_mut()) {
            let before = tools.len();
            tools.retain(|t| !t.as_str().is_some_and(|s| s.contains("lean-ctx")));
            if tools.len() < before {
                modified = true;
            }
        }
        if modified {
            backup_before_modify(&vscode_settings, dry_run);
            if let Ok(cleaned) = serde_json::to_string_pretty(&parsed) {
                if let Err(e) = safe_write(&vscode_settings, &content, &(cleaned + "\n"), dry_run) {
                    leftover!("Failed to update VS Code plan mode settings: {e}");
                } else {
                    let verb = if dry_run { "Would clean" } else { "✓" };
                    println!("  {verb} VS Code plan mode tools cleaned (other tools preserved)");
                    removed = true;
                }
            }
        }
    }

    // Claude Code: permissions.allow cleaned via hook cleanup (already handled there)

    removed
}

// ---------------------------------------------------------------------------
// Rules files removal (shared vs dedicated)
// ---------------------------------------------------------------------------

pub(super) fn remove_rules_files(home: &Path, dry_run: bool) -> bool {
    // Dedicated files: entirely owned by lean-ctx — safe to delete
    let dedicated_files: Vec<(&str, PathBuf)> = vec![
        (
            "Claude Code",
            lean_ctx::core::editor_registry::claude_rules_dir(home).join("lean-ctx.md"),
        ),
        (
            "CodeBuddy",
            lean_ctx::core::editor_registry::codebuddy_rules_dir(home).join("lean-ctx.md"),
        ),
        ("Cursor", home.join(".cursor/rules/lean-ctx.mdc")),
        (
            "Gemini CLI (legacy)",
            home.join(".gemini/rules/lean-ctx.md"),
        ),
        (
            "Gemini CLI (dedicated)",
            lean_ctx::rules_inject::gemini_dedicated_rules_path(home),
        ),
        (
            "Codex CLI",
            lean_ctx::core::home::resolve_codex_dir()
                .unwrap_or_else(|| home.join(".codex"))
                .join("LEAN-CTX.md"),
        ),
        ("Windsurf", home.join(".codeium/windsurf/rules/lean-ctx.md")),
        (
            "Zed",
            lean_ctx::core::editor_registry::zed_config_dir(home).join("rules/lean-ctx.md"),
        ),
        ("Cline", home.join(".cline/rules/lean-ctx.md")),
        ("Roo Code", home.join(".roo/rules/lean-ctx.md")),
        (
            "OpenCode (legacy)",
            home.join(".config/opencode/rules/lean-ctx.md"),
        ),
        ("Continue", home.join(".continue/rules/lean-ctx.md")),
        ("Amp", home.join(".ampcoder/rules/lean-ctx.md")),
        ("Qwen Code", home.join(".qwen/rules/lean-ctx.md")),
        ("Trae", home.join(".trae/rules/lean-ctx.md")),
        (
            "Amazon Q Developer",
            home.join(".aws/amazonq/rules/lean-ctx.md"),
        ),
        ("JetBrains IDEs", home.join(".jb-rules/lean-ctx.md")),
        (
            "Antigravity (legacy)",
            home.join(".gemini/antigravity/rules/lean-ctx.md"),
        ),
        (
            "Antigravity (dedicated)",
            lean_ctx::rules_inject::antigravity_dedicated_rules_path(home),
        ),
        (
            "Pi Coding Agent (legacy)",
            home.join(".pi/rules/lean-ctx.md"),
        ),
        ("AWS Kiro", home.join(".kiro/steering/lean-ctx.md")),
        ("Verdent", home.join(".verdent/rules/lean-ctx.md")),
        ("Crush", home.join(".config/crush/rules/lean-ctx.md")),
        ("OpenClaw", home.join(".openclaw/rules/lean-ctx.md")),
        ("Augment", home.join(".augment/rules/lean-ctx.md")),
        ("Qoder", home.join(".qoder/rules/lean-ctx.md")),
        ("Hermes Agent", home.join(".hermes/rules/lean-ctx.md")),
        (
            "OpenCode Plugin (legacy)",
            home.join(".config/opencode/plugins/lean-ctx.ts"),
        ),
    ];

    // Shared files: contain user content + lean-ctx block with markers.
    // Only remove the <!-- lean-ctx --> ... <!-- /lean-ctx --> section.
    let mut shared_files: Vec<(&str, PathBuf)> = vec![
        (
            "Claude Code (legacy)",
            lean_ctx::core::editor_registry::claude_state_dir(home).join("CLAUDE.md"),
        ),
        ("Claude Code (legacy home)", home.join(".claude/CLAUDE.md")),
        (
            "CodeBuddy",
            lean_ctx::core::editor_registry::codebuddy_state_dir(home).join("CODEBUDDY.md"),
        ),
        (
            "CodeBuddy (legacy home)",
            home.join(".codebuddy/CODEBUDDY.md"),
        ),
        ("Gemini CLI", home.join(".gemini/GEMINI.md")),
        (
            "Codex CLI (legacy)",
            lean_ctx::core::home::resolve_codex_dir()
                .unwrap_or_else(|| home.join(".codex"))
                .join("instructions.md"),
        ),
        ("VS Code", copilot_instructions_path(home)),
        ("Copilot CLI", home.join(".copilot/instructions.md")),
        ("OpenCode", home.join(".config/opencode/AGENTS.md")),
        (
            "Codex CLI",
            lean_ctx::core::home::resolve_codex_dir()
                .unwrap_or_else(|| home.join(".codex"))
                .join("AGENTS.md"),
        ),
        ("Hermes Agent", home.join(".hermes/HERMES.md")),
        ("Grok", home.join(".grok/AGENTS.md")),
        ("Antigravity", home.join(".gemini/AGENTS.md")),
        (
            "Pi Coding Agent",
            lean_ctx::core::editor_registry::pi_agents_path(home),
        ),
    ];
    // `PI_CODING_AGENT_DIR` is read at uninstall time; setup may have run
    // without it, so the default agent dir is cleaned as well.
    let pi_default = home.join(".pi/agent/AGENTS.md");
    if pi_default != lean_ctx::core::editor_registry::pi_agents_path(home) {
        shared_files.push(("Pi Coding Agent (default dir)", pi_default));
    }
    // lean-ctx only ever wrote a marked block into these files, so they skip
    // the pre-v13 heading heuristic: unless both marker lines are present,
    // they stay untouched.
    let marker_only = |name: &str| name == "Antigravity" || name.starts_with("Pi Coding Agent");

    let mut removed = false;

    // --- Dedicated-mode config registrations (#343) ---
    // Remove the auto-load entries we may have written into agent config files
    // (opencode.json `instructions[]`, .gemini/settings.json `context.fileName`).
    // Always attempt regardless of the current rules_injection mode, since a prior
    // dedicated install could have left these behind.
    if dry_run {
        let opencode_cfg = lean_ctx::core::opencode_config::resolve(home).path;
        if fs::read_to_string(&opencode_cfg)
            .is_ok_and(|c| c.contains("lean-ctx") && c.contains("instructions"))
        {
            println!("  Would remove lean-ctx instructions[] entry from OpenCode");
            removed = true;
        }
        let gemini_cfg = home.join(".gemini/settings.json");
        if fs::read_to_string(&gemini_cfg)
            .is_ok_and(|c| c.contains(lean_ctx::rules_inject::GEMINI_DEDICATED_CONTEXT_FILENAME))
        {
            println!("  Would remove lean-ctx context.fileName entry from Gemini CLI");
            removed = true;
        }
    } else {
        lean_ctx_hooks::hooks::agents::unregister_opencode_instructions(home);
        lean_ctx_hooks::hooks::agents::unregister_gemini_context_filename(home);
    }

    // --- Dedicated: remove the lean-ctx block; the file goes when nothing
    // but it (and a frontmatter) is left, otherwise the user's notes stay ---
    const HTML_START: &str = lean_ctx::core::rules_canonical::START_MARK;
    for (name, path) in &dedicated_files {
        if !path.exists() {
            continue;
        }
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        // Files at paths no client loads any more, and Codex's `LEAN-CTX.md`,
        // were written by releases without markers: lean-ctx owns them whole.
        let legacy = name.contains("(legacy)") || *name == "Codex CLI";
        if legacy {
            if !content.contains("lean-ctx") {
                continue;
            }
        } else if lean_ctx::marked_block::contains_marker_line(&content, HTML_START) {
            let file = lean_ctx::core::rules_canonical::RulesFile::parse(&content);
            if file.is_unterminated() {
                println!("  ! {name}: lean-ctx block has no end marker, left untouched");
                continue;
            }
            let rest = file.without_section();
            if !without_frontmatter(&rest).trim().is_empty() {
                backup_before_modify(path, dry_run);
                let rest = lean_ctx::marked_block::with_line_endings_of(
                    &content,
                    format!("{}\n", rest.trim_end()),
                );
                match safe_write_rules(path, &content, &rest, dry_run) {
                    Ok(()) => {
                        let verb = if dry_run { "Would clean" } else { "✓" };
                        println!("  {verb} Rules removed from {name} (user content preserved)");
                        removed = true;
                    }
                    Err(e) => leftover!("Failed to clean {name} rules: {e}"),
                }
                continue;
            }
        } else if !lean_ctx::marked_block::contains_marker_line(
            &content,
            "# Context Engineering Layer",
        ) {
            // Neither marker nor the pre-v13 heading: not lean-ctx's file.
            continue;
        }
        if let Err(e) = safe_remove(path, dry_run) {
            leftover!("Failed to remove {name} rules: {e}");
        } else {
            let verb = if dry_run { "Would remove" } else { "✓" };
            println!("  {verb} Rules removed from {name}");
            removed = true;
        }
    }

    // --- Shared: surgically remove lean-ctx section, keep user content ---
    // Two marker styles exist:
    //   1. HTML comment markers: `START_MARK` … `END_MARK`
    //   2. Old heading-based: `# Context Engineering Layer` (pre-v13)
    const HEADING_MARKER: &str = "# Context Engineering Layer";
    const HTML_END: &str = lean_ctx::core::rules_canonical::END_MARK;

    for (name, path) in &shared_files {
        if !path.exists() {
            continue;
        }
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        if !content.contains("lean-ctx") {
            continue;
        }

        let has_line = |marker| lean_ctx::marked_block::contains_marker_line(&content, marker);
        // Without its end line, the block's extent is unknown: removing
        // "until the next heading" would take the user's text with it, and the
        // backup goes once the write succeeds. Leave the file as it is.
        if lean_ctx::core::rules_canonical::RulesFile::parse(&content).is_unterminated() {
            println!("  ! {name}: lean-ctx block has no end marker, left untouched");
            continue;
        }
        let cleaned = if has_line(HTML_START) && has_line(HTML_END) {
            remove_marked_block(&content, HTML_START, HTML_END)
        } else if marker_only(name) {
            continue;
        } else if has_line(HEADING_MARKER) && has_line(HTML_END) {
            remove_marked_block(&content, HEADING_MARKER, HTML_END)
        } else {
            remove_lean_ctx_block_from_md(&content)
        };

        if cleaned.trim().is_empty() {
            backup_before_modify(path, dry_run);
            let _ = safe_remove(path, dry_run);
            let verb = if dry_run { "Would remove" } else { "✓" };
            println!("  {verb} Rules removed from {name} (file was lean-ctx only)");
            removed = true;
        } else if lf_trimmed(&cleaned) != lf_trimmed(&content) {
            backup_before_modify(path, dry_run);
            let cleaned = lean_ctx::marked_block::with_line_endings_of(&content, cleaned);
            if let Err(e) = safe_write_rules(path, &content, &cleaned, dry_run) {
                leftover!("Failed to clean {name} rules: {e}");
                continue;
            }
            let verb = if dry_run { "Would clean" } else { "✓" };
            println!("  {verb} Rules removed from {name} (user content preserved)");
            removed = true;
        }
    }

    // --- Hermes Agent: block-based removal from shared HERMES.md ---
    removed |= clean_hermes_rules(&home.join(".hermes/HERMES.md"), "Hermes Agent", dry_run);
    if let Ok(cwd) = std::env::current_dir() {
        removed |= clean_hermes_rules(&cwd.join(".hermes.md"), ".hermes.md", dry_run);
    }

    if !removed {
        println!("  · No rules files found");
    }
    removed
}

/// `content` without a leading YAML frontmatter block (Cursor `.mdc`,
/// Antigravity rules): a frontmatter alone is not user content worth a file.
fn without_frontmatter(content: &str) -> &str {
    let trimmed = content.trim_start_matches('\u{feff}').trim_start();
    let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
    else {
        return content;
    };
    rest.find("\n---").map_or(content, |end| {
        rest[end + 4..].trim_start_matches(['\r', '\n'])
    })
}

/// `text` with LF line endings and without surrounding whitespace: whether a
/// cleanup changed anything, whatever the file's line endings.
fn lf_trimmed(text: &str) -> String {
    text.replace("\r\n", "\n").trim().to_string()
}

/// Remove the lean-ctx block from a Hermes rules file. Reports and touches
/// the file only when the block was actually there; a rewrite keeps the
/// file's line endings.
fn clean_hermes_rules(path: &Path, label: &str, dry_run: bool) -> bool {
    let Ok(content) = fs::read_to_string(path) else {
        return false;
    };
    if !content.contains("lean-ctx") {
        return false;
    }
    let cleaned = remove_lean_ctx_block_from_md(&content);
    if lf_trimmed(&cleaned) == lf_trimmed(&content) {
        return false;
    }
    backup_before_modify(path, dry_run);
    let written = if cleaned.trim().is_empty() {
        safe_remove(path, dry_run).map_err(|e| e.to_string())
    } else {
        let cleaned = lean_ctx::marked_block::with_line_endings_of(&content, cleaned);
        safe_write_rules(path, &content, &cleaned, dry_run)
    };
    match written {
        Ok(()) => {
            let verb = if dry_run { "Would clean" } else { "✓" };
            println!("  {verb} Rules removed from {label}");
            true
        }
        Err(e) => {
            leftover!("Failed to clean {label} rules: {e}");
            false
        }
    }
}

/// Remove the lean-ctx block (marked or pre-v13 heading form) from `content`.
/// A start marker without its end line is left alone: the block's extent is
/// unknown, so nothing is removed.
fn remove_lean_ctx_block_from_md(content: &str) -> String {
    if lean_ctx::core::rules_canonical::RulesFile::parse(content).is_unterminated() {
        return content.to_string();
    }
    // Detect both HTML-comment markers and old heading-based markers.
    let start_marker = lean_ctx::core::rules_canonical::START_MARK;
    let end_marker = lean_ctx::core::rules_canonical::END_MARK;
    let heading = "# Context Engineering Layer";
    let mut out = String::with_capacity(content.len());
    let mut in_block = false;

    for line in content.lines() {
        // Whole marker lines only (GL #1158): a quoted marker is user text.
        if !in_block && (line.trim() == start_marker || line.trim() == heading) {
            in_block = true;
            continue;
        }
        if in_block {
            if line.trim() == end_marker {
                in_block = false;
                continue;
            }
            if line.starts_with('#') && line.trim() != heading {
                in_block = false;
                out.push_str(line);
                out.push('\n');
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }

    while out.starts_with('\n') {
        out.remove(0);
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

// ---------------------------------------------------------------------------
// Hook files removal
// ---------------------------------------------------------------------------

/// Apply hook cleanup result to a file: write cleaned content, remove if entirely
/// lean-ctx, or leave untouched on parse error / no changes.
fn apply_hook_cleanup(path: &Path, label: &str, content: &str, dry_run: bool) -> bool {
    let verb = if dry_run { "Would" } else { "✓" };
    match remove_lean_ctx_from_hooks_json(content) {
        HookCleanupResult::Cleaned(cleaned) => {
            if let Err(e) = safe_write(path, content, &cleaned, dry_run) {
                leftover!("Failed to update {label}: {e}");
                return false;
            }
            println!("  {verb} {label} cleaned (user settings preserved)");
            true
        }
        HookCleanupResult::EntirelyLeanCtx => {
            if let Err(e) = safe_remove(path, dry_run) {
                leftover!("Failed to remove {label}: {e}");
                return false;
            }
            println!("  {verb} {label} removed");
            true
        }
        HookCleanupResult::Unchanged => false,
        HookCleanupResult::ParseError => {
            leftover!("Could not parse {label}, leaving untouched");
            false
        }
    }
}

pub(super) fn remove_hook_files(home: &Path, dry_run: bool) -> bool {
    let claude_hooks_dir = lean_ctx::core::editor_registry::claude_state_dir(home).join("hooks");
    let codebuddy_hooks_dir =
        lean_ctx::core::editor_registry::codebuddy_state_dir(home).join("hooks");
    let hook_files: Vec<PathBuf> = vec![
        claude_hooks_dir.join("lean-ctx-rewrite.sh"),
        claude_hooks_dir.join("lean-ctx-redirect.sh"),
        claude_hooks_dir.join("lean-ctx-rewrite-native"),
        claude_hooks_dir.join("lean-ctx-redirect-native"),
        codebuddy_hooks_dir.join("lean-ctx-rewrite.sh"),
        codebuddy_hooks_dir.join("lean-ctx-redirect.sh"),
        codebuddy_hooks_dir.join("lean-ctx-rewrite-native"),
        codebuddy_hooks_dir.join("lean-ctx-redirect-native"),
        home.join(".cursor/hooks/lean-ctx-rewrite.sh"),
        home.join(".cursor/hooks/lean-ctx-redirect.sh"),
        home.join(".cursor/hooks/lean-ctx-rewrite-native"),
        home.join(".cursor/hooks/lean-ctx-redirect-native"),
        home.join(".gemini/hooks/lean-ctx-rewrite-gemini.sh"),
        home.join(".gemini/hooks/lean-ctx-redirect-gemini.sh"),
        home.join(".gemini/hooks/lean-ctx-hook-gemini.sh"),
        lean_ctx::core::home::resolve_codex_dir()
            .unwrap_or_else(|| home.join(".codex"))
            .join("hooks/lean-ctx-rewrite-codex.sh"),
        home.join(".codeium/windsurf/hooks/lean-ctx-rewrite.sh"),
        home.join(".codeium/windsurf/hooks/lean-ctx-redirect.sh"),
        home.join(".github/hooks/lean-ctx-rewrite.sh"),
        home.join(".github/hooks/lean-ctx-redirect.sh"),
        home.join(".qoder/hooks/lean-ctx-rewrite.sh"),
        home.join(".qoder/hooks/lean-ctx-redirect.sh"),
        home.join(".grok/hooks/lean-ctx.json"),
    ];

    let mut removed = false;
    for path in &hook_files {
        if path.exists() {
            if let Err(e) = safe_remove(path, dry_run) {
                leftover!("Failed to remove hook {}: {e}", path.display());
            } else {
                removed = true;
            }
        }
    }

    if removed {
        let verb = if dry_run { "Would remove" } else { "✓" };
        println!("  {verb} Hook scripts removed");
    }

    // Claude Code global settings: surgically remove lean-ctx hook entries
    // Both settings.json and settings.local.json can contain hooks
    for claude_settings_name in ["settings.json", "settings.local.json"] {
        let claude_settings =
            lean_ctx::core::editor_registry::claude_state_dir(home).join(claude_settings_name);
        if !claude_settings.exists() {
            continue;
        }
        let Ok(content) = fs::read_to_string(&claude_settings) else {
            continue;
        };
        if !content.contains("lean-ctx") {
            continue;
        }
        backup_before_modify(&claude_settings, dry_run);
        removed |= apply_hook_cleanup(
            &claude_settings,
            &format!("Claude Code {claude_settings_name}"),
            &content,
            dry_run,
        );
    }

    // CodeBuddy global settings: surgically remove lean-ctx hook entries
    for codebuddy_settings_name in ["settings.json", "settings.local.json"] {
        let codebuddy_settings = lean_ctx::core::editor_registry::codebuddy_state_dir(home)
            .join(codebuddy_settings_name);
        if !codebuddy_settings.exists() {
            continue;
        }
        let Ok(content) = fs::read_to_string(&codebuddy_settings) else {
            continue;
        };
        if !content.contains("lean-ctx") {
            continue;
        }
        backup_before_modify(&codebuddy_settings, dry_run);
        removed |= apply_hook_cleanup(
            &codebuddy_settings,
            &format!("CodeBuddy {codebuddy_settings_name}"),
            &content,
            dry_run,
        );
    }

    // Antigravity CLI (`agy`) installs hooks as a *plugin* under
    // ~/.gemini/config/plugins/lean-ctx (registered in import_manifest.json),
    // not as a hooks block in any settings.json (GH #284). Remove that plugin
    // and its manifest entry surgically.
    let plugin_present = lean_ctx_hooks::hooks::agents::antigravity_cli_plugin_dir(home).exists();
    if dry_run {
        if plugin_present {
            removed = true;
            println!("  Would remove Antigravity CLI plugin");
        }
    } else if lean_ctx_hooks::hooks::agents::uninstall_antigravity_cli_plugin(home) {
        removed = true;
        println!("  ✓ Antigravity CLI plugin removed");
    }

    // Kiro's hook file and Cline's hook script are LeanCTX's own files.
    let kiro_cline = lean_ctx_hooks::hooks::agents::kiro_cline_hooks::kiro_hook_installed(home)
        || lean_ctx_hooks::hooks::agents::kiro_cline_hooks::cline_hook_installed(home);
    if dry_run {
        if kiro_cline {
            removed = true;
            println!("  Would remove Kiro / Cline hooks");
        }
    } else if lean_ctx_hooks::hooks::agents::kiro_cline_hooks::remove_kiro_cline_hooks(home) {
        removed = true;
        println!("  ✓ Kiro / Cline hooks removed");
    }

    // hooks.json: surgically remove lean-ctx entries instead of deleting
    for (label, hj_path) in [
        ("Cursor", home.join(".cursor/hooks.json")),
        (
            "Codex",
            lean_ctx::core::home::resolve_codex_dir()
                .unwrap_or_else(|| home.join(".codex"))
                .join("hooks.json"),
        ),
        ("Windsurf", home.join(".codeium/windsurf/hooks.json")),
        ("Qoder", home.join(".qoder/settings.json")),
        ("Copilot (global)", home.join(".copilot/hooks/hooks.json")),
        (
            "Copilot (legacy global)",
            home.join(".github/hooks/hooks.json"),
        ),
        ("Gemini CLI", home.join(".gemini/settings.json")),
    ] {
        if !hj_path.exists() {
            continue;
        }
        let Ok(content) = fs::read_to_string(&hj_path) else {
            continue;
        };
        if !content.contains("lean-ctx") {
            continue;
        }

        backup_before_modify(&hj_path, dry_run);
        removed |= apply_hook_cleanup(&hj_path, label, &content, dry_run);
    }

    removed
}

/// Result of attempting to remove lean-ctx from a JSON config file.
#[derive(Debug)]
pub(super) enum HookCleanupResult {
    /// No lean-ctx references found; file unchanged.
    Unchanged,
    /// lean-ctx entries removed; cleaned JSON content with remaining settings returned.
    Cleaned(String),
    /// File is entirely lean-ctx-only; safe to delete.
    EntirelyLeanCtx,
    /// JSON parse failed; file should NOT be touched.
    ParseError,
}

/// Remove shadow-mode permission denies (read/grep/glob/bash = "deny") from
/// an opencode.json content string. Returns `Some(cleaned)` if entries were
/// removed, or `None` if no shadow permission entries were found.
fn remove_shadow_permissions_from_json(content: &str) -> Option<String> {
    let mut json: serde_json::Value = serde_json::from_str(content).ok()?;
    let obj = json.as_object_mut()?;
    let perms = obj.get_mut("permission")?.as_object_mut()?;

    let shadow_tools = ["read", "grep", "glob", "bash"];
    let mut changed = false;
    for &tool in &shadow_tools {
        if perms.get(tool).and_then(|v| v.as_str()) == Some("deny") {
            perms.remove(tool);
            changed = true;
        }
    }

    if !changed {
        return None;
    }

    if perms.is_empty() {
        obj.remove("permission");
    }

    serde_json::to_string_pretty(&json).ok()
}

/// Check if a single string value references lean-ctx.
fn str_is_lean_ctx(s: &str) -> bool {
    s.contains("lean-ctx")
}

/// For flat hook entries: check `command`, `bash`, or any string field for lean-ctx.
fn flat_entry_is_lean_ctx(entry: &serde_json::Value) -> bool {
    let Some(obj) = entry.as_object() else {
        return false;
    };
    for key in ["command", "bash"] {
        if let Some(serde_json::Value::String(s)) = obj.get(key)
            && str_is_lean_ctx(s)
        {
            return true;
        }
    }
    false
}

/// For nested hook entries (`{matcher, hooks: [{command: ...}]}`):
/// Remove only lean-ctx sub-hooks, preserving user hooks in the same group.
/// Returns true if the entry was modified or should be removed entirely.
fn clean_nested_entry(entry: &mut serde_json::Value) -> bool {
    let Some(obj) = entry.as_object_mut() else {
        return false;
    };
    let Some(sub_hooks) = obj.get_mut("hooks").and_then(|h| h.as_array_mut()) else {
        return false;
    };
    let before = sub_hooks.len();
    sub_hooks.retain(|h| !flat_entry_is_lean_ctx(h));
    sub_hooks.len() < before
}

/// Remove lean-ctx hook entries from hooks/settings JSON, preserving other entries.
///
/// Handles multiple formats:
/// - Flat: `{command: "lean-ctx ..."}` (Cursor hooks.json)
/// - Nested: `{matcher: "...", hooks: [{type: "command", command: "lean-ctx ..."}]}` (Claude/Codex)
/// - Copilot: `{bash: "lean-ctx ..."}` (Copilot hooks)
pub(super) fn remove_lean_ctx_from_hooks_json(content: &str) -> HookCleanupResult {
    let Ok(mut parsed) = lean_ctx::core::jsonc::parse_jsonc(content) else {
        return HookCleanupResult::ParseError;
    };
    let mut modified = false;

    // Clean permissions.allow AND permissions.deny entries like "mcp__lean-ctx__*"
    for perm_key in ["allow", "deny"] {
        if let Some(perms) = parsed
            .get_mut("permissions")
            .and_then(|p| p.get_mut(perm_key))
            .and_then(|a| a.as_array_mut())
        {
            let before = perms.len();
            perms.retain(|p| !p.as_str().is_some_and(|s| s.contains("lean-ctx")));
            if perms.len() < before {
                modified = true;
            }
        }
    }

    if let Some(hooks) = parsed.get_mut("hooks").and_then(|h| h.as_object_mut()) {
        for entries in hooks.values_mut() {
            if let Some(arr) = entries.as_array_mut() {
                let before = arr.len();

                // First: clean sub-hooks inside nested entries
                for entry in arr.iter_mut() {
                    if clean_nested_entry(entry) {
                        modified = true;
                    }
                }

                // Remove entries that are now empty nested groups
                arr.retain(|entry| {
                    if let Some(sub) = entry.get("hooks").and_then(|h| h.as_array())
                        && sub.is_empty()
                    {
                        return false;
                    }
                    true
                });

                // Then: remove flat entries that are lean-ctx
                arr.retain(|entry| {
                    if entry.get("hooks").is_some() {
                        return true; // nested — already handled above
                    }
                    !flat_entry_is_lean_ctx(entry)
                });

                if arr.len() < before {
                    modified = true;
                }
            }
        }
    }

    // Claude Code status line: a wrapped command goes back, our own entry goes.
    if lean_ctx_hooks::hooks::agents::remove_lean_ctx_statusline(&mut parsed) {
        modified = true;
    }

    if !modified {
        return HookCleanupResult::Unchanged;
    }

    // Remove empty event arrays after cleanup
    if let Some(hooks) = parsed.get_mut("hooks").and_then(|h| h.as_object_mut()) {
        hooks.retain(|_, v| v.as_array().is_none_or(|a| !a.is_empty()));
    }

    // Remove empty permissions arrays and empty permissions object
    if let Some(perms) = parsed
        .get_mut("permissions")
        .and_then(|p| p.as_object_mut())
    {
        for key in ["allow", "deny"] {
            if perms
                .get(key)
                .and_then(|a| a.as_array())
                .is_some_and(Vec::is_empty)
            {
                perms.remove(key);
            }
        }
    }
    if parsed
        .get("permissions")
        .and_then(|p| p.as_object())
        .is_some_and(serde_json::Map::is_empty)
    {
        parsed.as_object_mut().map(|o| o.remove("permissions"));
    }

    // Check if any meaningful content remains. `version` / `$schema` are
    // format boilerplate written by installers (e.g. Copilot hooks.json
    // `{"hooks": {}, "version": 1}`) — an otherwise-empty file is still
    // entirely lean-ctx-owned and safe to delete (GL #558).
    let has_remaining = parsed.as_object().is_some_and(|obj| {
        obj.iter().any(|(key, val)| match key.as_str() {
            "hooks" => val.as_object().is_some_and(|h| !h.is_empty()),
            "version" | "$schema" => false,
            _ => !val.is_null(),
        })
    });

    let pretty = match serde_json::to_string_pretty(&parsed) {
        Ok(s) => s + "\n",
        Err(_) => return HookCleanupResult::ParseError,
    };

    if has_remaining {
        HookCleanupResult::Cleaned(pretty)
    } else {
        HookCleanupResult::EntirelyLeanCtx
    }
}
